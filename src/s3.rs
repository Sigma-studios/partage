//! An S3 endpoint for apps, on its own host name (`s3.` before
//! partage's, or `PARTAGE_S3_URL`): each
//! bucket is a folder of the Drive. `s3s` speaks the protocol (signatures,
//! XML); this file says what each request does to the Drive.
//!
//! What differs from the Drive's other files: names are kept to the letter or
//! refused, what apps delete or replace is kept 7 days and then leaves the
//! box too, and changes reach a manifest within the hour (see `sync`).

use crate::{
    App,
    crypt::{self, Sealer},
    drive::{self, DriveError, PIECE_STALL, Session, Sink, Upload},
    drive_db::{Expect, NewFile, Node, Refused, S3Put, Version, etag_of},
    now,
    s3_db::{AccessKey, Bucket as BucketRow, Item, Multi, Part as PartRow},
};
use axum::{
    body::Body as WebBody,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{Stream, StreamExt};
use md5::{Digest, Md5};
use s3s::{
    S3, S3Error, S3ErrorCode, S3Request, S3Response, S3Result,
    access::{S3Access, S3AccessContext},
    auth::{S3Auth, SecretKey},
    checksum::ChecksumHasher,
    dto::*,
    host::SingleDomain,
    s3_error,
    service::{S3Service, S3ServiceBuilder},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};

/// Uploads in parts nobody continued for this long are dropped.
const MULTI_DAYS: i64 = 7;
/// A finished upload in parts answers at once if joining them takes less;
/// otherwise the answer trickles until it is done.
const JOIN_WAIT: Duration = Duration::from_secs(5);
const MAX_META: usize = 8 * 1024;

// The host name, and what every answer there needs.

/// `https://s3.files.example.com` for `https://files.example.com`; `None` if
/// that is not a name another can go in front of (an address, `localhost`).
pub fn url_beside(public: &str) -> Option<String> {
    let (scheme, host) = public.split_once("://")?;
    let name = host.split(':').next()?;
    let last = name.rsplit_once('.')?.1;
    (last.chars().any(|c| c.is_ascii_alphabetic()) && !host.contains(['/', '[']))
        .then(|| format!("{scheme}://s3.{host}"))
}

pub struct Endpoint {
    /// As shown to the admin, like `https://s3.example.com`.
    pub url: String,
    /// `s3.example.com`, with its port if it has one.
    host: String,
    service: S3Service,
}

impl Endpoint {
    pub fn new(app: &Arc<App>, url: &str) -> anyhow::Result<Self> {
        let url = url.trim_end_matches('/').to_string();
        let host = url
            .split_once("://")
            .map_or(url.as_str(), |(_, h)| h)
            .to_ascii_lowercase();
        anyhow::ensure!(
            !host.contains('/'),
            "PARTAGE_S3_URL must be a host name of its own, without a path"
        );
        if let Some(public) = &app.cfg.public_url {
            anyhow::ensure!(
                public.split_once("://").map_or(public.as_str(), |(_, h)| h) != host,
                "PARTAGE_S3_URL must not be the host of PARTAGE_PUBLIC_URL"
            );
        }
        let mut b = S3ServiceBuilder::new(Buckets {
            app: app.clone(),
            joining: Default::default(),
        });
        b.set_auth(Keys(app.clone()));
        b.set_access(Rules(app.clone()));
        b.set_host(SingleDomain::new(&host).map_err(|e| anyhow::anyhow!("PARTAGE_S3_URL: {e}"))?);
        let mut config = s3s::config::S3Config::default();
        // The Drive's own limits apply instead.
        config.put_object_max_size = None;
        config.allow_post_signature = false;
        // Old, but what boto3 signs links with unless told otherwise.
        config.enable_sig_v2 = true;
        b.set_config(Arc::new(s3s::config::StaticConfigProvider::new(Arc::new(
            config,
        ))));
        Ok(Self {
            url,
            host,
            service: b.build(),
        })
    }

    /// The endpoint itself, or a bucket's name in front of it.
    fn answers(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        host == self.host
            || host
                .strip_suffix(&self.host)
                .is_some_and(|b| b.ends_with('.'))
    }
}

/// Requests to the endpoint's host go to the S3 service, and only there: what
/// apps store never shares an origin with the admin's session.
pub async fn route(
    State(endpoint): State<Option<Arc<Endpoint>>>,
    req: Request,
    next: Next,
) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
        .unwrap_or("");
    let Some(e) = endpoint.filter(|e| e.answers(host)) else {
        return next.run(req).await;
    };
    // Browsers ask before sending a presigned upload. Any site may: requests
    // are allowed by their signature, never by a cookie.
    let asked = req
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .cloned();
    let mut res = if req.method() == Method::OPTIONS {
        let mut res = StatusCode::NO_CONTENT.into_response();
        let h = res.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, HEAD, PUT, POST, DELETE"),
        );
        if let Some(v) = asked {
            h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, v);
        }
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("86400"),
        );
        res
    } else {
        match e.service.call(req.map(s3s::Body::http_body_unsync)).await {
            Ok(res) => res.map(WebBody::new),
            Err(e) => {
                tracing::error!("s3: {e}");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    };
    let h = res.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(
            "ETag, Content-Length, Content-Range, Content-Disposition, Last-Modified, x-amz-request-id",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

// Who may do what.

struct Keys(Arc<App>);

#[async_trait::async_trait]
impl S3Auth for Keys {
    async fn get_secret_key(&self, access_key: &str) -> S3Result<SecretKey> {
        match self.0.db.access_key(access_key).map_err(internal)? {
            Some(k) => Ok(SecretKey::from(k.secret)),
            None => Err(s3_error!(InvalidAccessKeyId, "Unknown access key")),
        }
    }
}

struct Rules(Arc<App>);

const READS: [&str; 10] = [
    "GetObject",
    "HeadObject",
    "GetObjectTagging",
    "ListObjects",
    "ListObjectsV2",
    "HeadBucket",
    "GetBucketLocation",
    "GetBucketVersioning",
    "ListMultipartUploads",
    "ListParts",
];

/// Whether a key may do an operation on a bucket (`None`: no bucket named).
fn allowed(key: &AccessKey, op: &str, bucket: Option<&str>) -> bool {
    match bucket {
        None => op == "ListBuckets",
        Some(b) => b == key.bucket && (!key.read_only || READS.contains(&op)),
    }
}

#[async_trait::async_trait]
impl S3Access for Rules {
    async fn check(&self, cx: &mut S3AccessContext<'_>) -> S3Result<()> {
        let db = &self.0.db;
        let op = cx.s3_op().name();
        let bucket = cx.s3_path().get_bucket_name();
        let Some(credentials) = cx.credentials() else {
            // Without a signature: downloads from public buckets, as stored.
            if let Some(b) = bucket
                && matches!(op, "GetObject" | "HeadObject")
                && db.bucket(b).map_err(internal)?.is_some_and(|b| b.public)
                && !cx.uri().query().is_some_and(|q| q.contains("response-"))
            {
                return Ok(());
            }
            return Err(s3_error!(AccessDenied, "This needs a signature"));
        };
        let Some(key) = db.access_key(&credentials.access_key).map_err(internal)? else {
            return Err(s3_error!(InvalidAccessKeyId, "Unknown access key"));
        };
        if key.last_used.is_none_or(|t| now() - t > 300) {
            db.access_key_used(&key.id, now()).map_err(internal)?;
        }
        if !allowed(&key, op, bucket) {
            return Err(s3_error!(AccessDenied, "This key does not allow that"));
        }
        cx.extensions_mut().insert(key);
        Ok(())
    }
}

/// Who a deletion or an upload is by, in the Drive's pages.
fn actor<T>(req: &S3Request<T>) -> String {
    match req.extensions.get::<AccessKey>() {
        Some(k) => format!("app:{}", k.label),
        None => "app:?".into(),
    }
}

// Errors.

fn internal(e: impl Into<anyhow::Error>) -> S3Error {
    let e = e.into();
    tracing::error!("s3: {e:#}");
    s3_error!(InternalError, "Something went wrong on the server")
}

/// An error S3 has no name for, with a status clients do not retry on.
fn custom(name: &str, status: StatusCode, message: String) -> S3Error {
    let mut e = S3Error::with_message(S3ErrorCode::Custom(name.into()), message);
    e.set_status_code(status);
    e
}

fn refused(r: Refused) -> S3Error {
    match r {
        Refused::Condition => s3_error!(PreconditionFailed, "The condition does not hold"),
        Refused::Folder => s3_error!(
            InvalidArgument,
            "Other keys start with this one and a slash: keys here are files in folders, and one name cannot be both"
        ),
    }
}

fn drive_error(e: DriveError) -> S3Error {
    match e {
        DriveError::Bad(m) => S3Error::with_message(S3ErrorCode::InvalidArgument, m),
        DriveError::Full(m) => custom("QuotaExceeded", StatusCode::FORBIDDEN, m),
        DriveError::Gone(_) => s3_error!(NoSuchBucket, "The bucket's folder is gone"),
        DriveError::Unavailable(m) => S3Error::with_message(S3ErrorCode::ServiceUnavailable, m),
        DriveError::Refused(r) => refused(r),
        DriveError::Internal(e) => match e.downcast::<Refused>() {
            Ok(r) => refused(r),
            Err(e) => internal(e),
        },
    }
}

// What is stored along with a file.

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct Meta {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    user: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_disposition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_encoding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires: Option<String>,
}

/// The headers an app sent to be stored, as JSON (`None` if there are none).
macro_rules! meta_of {
    ($input:expr) => {
        Meta {
            user: $input
                .metadata
                .take()
                .map(|m| m.into_iter().collect())
                .unwrap_or_default(),
            cache_control: $input.cache_control.take(),
            content_disposition: $input.content_disposition.take(),
            content_encoding: $input.content_encoding.take().and_then(stored_encoding),
            content_language: $input.content_language.take(),
            expires: $input.expires.take(),
        }
        .to_json()
    };
}

/// `aws-chunked` is how the request was sent, not what the file is.
fn stored_encoding(v: String) -> Option<String> {
    let kept: Vec<&str> = v
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty() && !e.eq_ignore_ascii_case("aws-chunked"))
        .collect();
    (!kept.is_empty()).then(|| kept.join(", "))
}

impl Meta {
    fn to_json(&self) -> S3Result<Option<String>> {
        let json = serde_json::to_string(self).map_err(internal)?;
        if json.len() > MAX_META {
            return Err(s3_error!(MetadataTooLarge, "Too much metadata"));
        }
        Ok((json != "{}").then_some(json))
    }

    fn read(v: &Version) -> Self {
        v.s3_meta
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .unwrap_or_default()
    }
}

fn content_type(given: Option<String>) -> String {
    given
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "application/octet-stream".into())
}

fn refuse_customer_keys(algorithm: &Option<String>) -> S3Result<()> {
    if algorithm.is_some() {
        return Err(s3_error!(
            NotImplemented,
            "Encryption with your own keys is not supported"
        ));
    }
    Ok(())
}

fn time(ts: i64) -> Timestamp {
    Timestamp::from(UNIX_EPOCH + Duration::from_secs(ts.max(0) as u64))
}

fn etag(v: &Version) -> ETag {
    ETag::Strong(etag_of(v.etag.as_deref(), &v.sha256))
}

/// For listings asked with `encoding-type=url`.
fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// Conditions.

struct Conditions {
    if_match: Option<ETagCondition>,
    if_none_match: Option<ETagCondition>,
    if_modified_since: Option<Timestamp>,
    if_unmodified_since: Option<Timestamp>,
}

impl Conditions {
    /// `Err(false)`: does not hold; `Err(true)`: nothing newer to send.
    fn check(&self, tag: &ETag, modified: i64) -> Result<(), bool> {
        let is = |c: &ETagCondition| match c {
            ETagCondition::Any => true,
            ETagCondition::ETag(t) => t.weak_cmp(tag),
        };
        match (&self.if_match, &self.if_unmodified_since) {
            (Some(c), _) if !is(c) => return Err(false),
            (None, Some(t)) if time(modified) > *t => return Err(false),
            _ => {}
        }
        match (&self.if_none_match, &self.if_modified_since) {
            (Some(c), _) if is(c) => Err(true),
            (None, Some(t)) if time(modified) <= *t => Err(true),
            _ => Ok(()),
        }
    }

    fn for_read(&self, tag: &ETag, modified: i64) -> S3Result<()> {
        self.check(tag, modified).map_err(|unchanged| {
            if unchanged {
                let mut e = S3Error::new(S3ErrorCode::NotModified);
                let mut h = HeaderMap::new();
                if let Ok(v) = tag.to_http_header() {
                    h.insert(header::ETAG, v);
                }
                e.set_headers(h);
                e
            } else {
                refused(Refused::Condition)
            }
        })
    }
}

fn expect(
    if_match: &Option<ETagCondition>,
    if_none_match: &Option<ETagCondition>,
) -> S3Result<Expect> {
    match (if_match, if_none_match) {
        (None, None) => Ok(Expect::Anything),
        (None, Some(ETagCondition::Any)) => Ok(Expect::Nothing),
        (Some(ETagCondition::ETag(t)), None) => Ok(Expect::Etag(t.value().to_string())),
        _ => Err(s3_error!(NotImplemented, "Unsupported condition")),
    }
}

// Checksums.

/// Checks what a client says about the bytes it sends: `Content-MD5`, and
/// `x-amz-checksum-*`, before the body or after it.
struct Sums {
    md5: Md5,
    hasher: ChecksumHasher,
    said: Checksum,
    content_md5: Option<String>,
}

macro_rules! sums_of {
    ($input:expr, $trailers:expr) => {
        Sums::new(
            Checksum {
                checksum_crc32: $input.checksum_crc32.take(),
                checksum_crc32c: $input.checksum_crc32c.take(),
                checksum_crc64nvme: $input.checksum_crc64nvme.take(),
                checksum_sha1: $input.checksum_sha1.take(),
                checksum_sha256: $input.checksum_sha256.take(),
                ..Default::default()
            },
            $input.content_md5.take(),
            $trailers,
        )
    };
}

/// Copies the checksums verified into an answer.
macro_rules! with_sums {
    ($output:expr, $sums:expr) => {{
        let (mut o, s) = ($output, $sums);
        o.checksum_crc32 = s.checksum_crc32;
        o.checksum_crc32c = s.checksum_crc32c;
        o.checksum_crc64nvme = s.checksum_crc64nvme;
        o.checksum_sha1 = s.checksum_sha1;
        o.checksum_sha256 = s.checksum_sha256;
        o
    }};
}

impl Sums {
    /// `announced` is the request's `x-amz-trailer`.
    fn new(said: Checksum, content_md5: Option<String>, headers: &HeaderMap) -> Self {
        let announced = headers
            .get("x-amz-trailer")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let after = |name: &str| announced.split(',').any(|t| t.trim() == name);
        let mut hasher = ChecksumHasher::default();
        if said.checksum_crc32.is_some() || after("x-amz-checksum-crc32") {
            hasher.crc32 = Some(Default::default());
        }
        if said.checksum_crc32c.is_some() || after("x-amz-checksum-crc32c") {
            hasher.crc32c = Some(Default::default());
        }
        if said.checksum_crc64nvme.is_some() || after("x-amz-checksum-crc64nvme") {
            hasher.crc64nvme = Some(Default::default());
        }
        if said.checksum_sha1.is_some() || after("x-amz-checksum-sha1") {
            hasher.sha1 = Some(s3s::crypto::Checksum::new());
        }
        if said.checksum_sha256.is_some() || after("x-amz-checksum-sha256") {
            hasher.sha256 = Some(s3s::crypto::Checksum::new());
        }
        Self {
            md5: Md5::new(),
            hasher,
            said,
            content_md5,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.md5.update(data);
        self.hasher.update(data);
    }

    /// The MD5 in hex and the checksums, if they are what the client said.
    fn finish(mut self, trailers: Option<&s3s::TrailingHeaders>) -> S3Result<(String, Checksum)> {
        let md5 = self.md5.finalize();
        if let Some(said) = &self.content_md5
            && base64::engine::general_purpose::STANDARD.encode(md5) != said.trim()
        {
            return Err(s3_error!(BadDigest, "The Content-MD5 does not match"));
        }
        if let Some(t) = trailers {
            t.read(|h| {
                let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(String::from);
                let s = &mut self.said;
                for (slot, name) in [
                    (&mut s.checksum_crc32, "x-amz-checksum-crc32"),
                    (&mut s.checksum_crc32c, "x-amz-checksum-crc32c"),
                    (&mut s.checksum_crc64nvme, "x-amz-checksum-crc64nvme"),
                    (&mut s.checksum_sha1, "x-amz-checksum-sha1"),
                    (&mut s.checksum_sha256, "x-amz-checksum-sha256"),
                ] {
                    if let Some(v) = get(name) {
                        *slot = Some(v);
                    }
                }
            });
        }
        let real = self.hasher.finalize();
        let s = &self.said;
        for (said, real) in [
            (&s.checksum_crc32, &real.checksum_crc32),
            (&s.checksum_crc32c, &real.checksum_crc32c),
            (&s.checksum_crc64nvme, &real.checksum_crc64nvme),
            (&s.checksum_sha1, &real.checksum_sha1),
            (&s.checksum_sha256, &real.checksum_sha256),
        ] {
            if said.is_some() && said != real {
                return Err(s3_error!(BadDigest, "The checksum does not match"));
            }
        }
        Ok((crypt::hex(&md5), real))
    }
}

async fn next_piece<S, E>(body: &mut S) -> S3Result<Option<axum::body::Bytes>>
where
    S: Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    match tokio::time::timeout(PIECE_STALL, body.next()).await {
        Err(_) => Err(s3_error!(RequestTimeout, "The upload stalled")),
        Ok(None) => Ok(None),
        Ok(Some(Ok(b))) => Ok(Some(b)),
        Ok(Some(Err(e))) => {
            tracing::info!("s3: an upload broke off: {e}");
            Err(s3_error!(
                IncompleteBody,
                "The body was cut off, or does not match its signature"
            ))
        }
    }
}

fn announced_size(length: Option<i64>, body: &Option<StreamingBlob>) -> S3Result<u64> {
    use s3s::stream::ByteStream;
    length
        .and_then(|n| u64::try_from(n).ok())
        .or_else(|| match body {
            Some(b) => b.remaining_length().exact().map(|n| n as u64),
            None => Some(0),
        })
        .ok_or_else(|| s3_error!(MissingContentLength, "Say how long the body is"))
}

// Parts of uploads, waiting for the others.

fn part_path(app: &App, file: &str) -> PathBuf {
    app.drive.dir.join("parts").join(file)
}

async fn delete_part(app: &App, p: &PartRow) {
    let r = if p.remote {
        match app.drive.remote() {
            Some(r) => r.remove(&r.cfg.part_path(&p.file)).await,
            None => Ok(()),
        }
    } else {
        tokio::fs::remove_file(part_path(app, &p.file))
            .await
            .map_err(Into::into)
    };
    // The sweeps look for what is left behind.
    if let Err(e) = r {
        tracing::warn!("s3: deleting a part: {e:#}");
    }
}

async fn drop_multi(app: &App, id: &str) -> anyhow::Result<()> {
    for p in app.db.remove_multi(id)? {
        delete_part(app, &p).await;
    }
    Ok(())
}

/// Hourly: drops uploads in parts nobody continues, and parts on this server
/// whose upload is gone.
pub async fn sweep(app: Arc<App>) {
    loop {
        if let Err(e) = sweep_once(&app).await {
            tracing::error!("s3: cleaning up uploads: {e:#}");
        }
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

async fn sweep_once(app: &App) -> anyhow::Result<()> {
    for id in app.db.stale_multis(now() - MULTI_DAYS * 86400)? {
        tracing::info!("s3: dropping an upload left unfinished for {MULTI_DAYS} days");
        drop_multi(app, &id).await?;
    }
    let mut dir = tokio::fs::read_dir(app.drive.dir.join("parts")).await?;
    while let Some(e) = dir.next_entry().await? {
        // One being written is not in the database yet.
        let old = e
            .metadata()
            .await?
            .modified()?
            .elapsed()
            .is_ok_and(|age| age > Duration::from_secs(86400));
        if old && !app.db.part_exists(&e.file_name().to_string_lossy())? {
            tokio::fs::remove_file(e.path()).await?;
        }
    }
    Ok(())
}

/// Deletes a part written but not recorded, however its request ends.
struct Unrecorded {
    app: Arc<App>,
    part: Option<PartRow>,
}

impl Drop for Unrecorded {
    fn drop(&mut self) {
        if let Some(p) = self.part.take() {
            if p.remote {
                let app = self.app.clone();
                tokio::spawn(async move { delete_part(&app, &p).await });
            } else {
                let _ = std::fs::remove_file(part_path(&self.app, &p.file));
            }
        }
    }
}

// The operations.

struct Buckets {
    app: Arc<App>,
    /// Uploads whose parts are being joined.
    joining: Arc<Mutex<HashSet<String>>>,
}

struct Joining(Arc<Mutex<HashSet<String>>>, String);

impl Drop for Joining {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

/// A key as the folders and the name it makes in the Drive.
fn split_key(key: &str) -> S3Result<(Vec<&str>, &str)> {
    let mut parts: Vec<&str> = key.split('/').collect();
    for p in &parts {
        drive::check_key_part(p)
            .map_err(|m| S3Error::with_message(S3ErrorCode::InvalidArgument, m))?;
    }
    let name = parts.pop().unwrap_or("");
    Ok((parts, name))
}

impl Buckets {
    fn bucket(&self, name: &str) -> S3Result<BucketRow> {
        let gone = || s3_error!(NoSuchBucket, "No such bucket");
        let b = self
            .app
            .db
            .bucket(name)
            .map_err(internal)?
            .ok_or_else(gone)?;
        match self.app.db.node(&b.node).map_err(internal)? {
            Some(n) if n.trashed_at.is_none() => Ok(b),
            _ => Err(gone()),
        }
    }

    /// What is at a path of a bucket; `path` may not be a possible key.
    fn node_at(&self, bucket: &BucketRow, path: &str) -> S3Result<Option<Node>> {
        let db = &self.app.db;
        let mut found = None;
        let mut dir = bucket.node.clone();
        for part in path.split('/') {
            if found.as_ref().is_some_and(|n: &Node| !n.dir) {
                return Ok(None);
            }
            match db.child(&dir, part).map_err(internal)? {
                Some(n) => {
                    dir = n.id.clone();
                    found = Some(n);
                }
                None => return Ok(None),
            }
        }
        Ok(found)
    }

    /// The file at a key.
    fn file(&self, bucket: &BucketRow, key: &str) -> S3Result<Option<(Node, Version)>> {
        let Some(n) = self.node_at(bucket, key)?.filter(|n| !n.dir) else {
            return Ok(None);
        };
        let v = match &n.version {
            Some(v) => self.app.db.version(v).map_err(internal)?,
            None => None,
        };
        Ok(v.map(|v| (n, v)))
    }

    /// A folder an app made: the empty object `folder/`.
    fn marker(&self, bucket: &BucketRow, key: &str) -> S3Result<Option<Node>> {
        let Some(path) = key.strip_suffix('/') else {
            return Ok(None);
        };
        match self.node_at(bucket, path)? {
            Some(n) if n.dir && self.app.db.is_marker(&n.id).map_err(internal)? => Ok(Some(n)),
            _ => Ok(None),
        }
    }

    /// Whether a file can go at `key`: before any of its bytes are taken.
    fn check_place(&self, bucket: &BucketRow, key: &str) -> S3Result<()> {
        let (folders, name) = split_key(key)?;
        let mut dir = bucket.node.clone();
        for f in folders {
            match self.app.db.child(&dir, f).map_err(internal)? {
                Some(n) if n.dir => dir = n.id,
                Some(_) => {
                    return Err(s3_error!(
                        InvalidArgument,
                        "The start of this key is a key itself: keys here are files in folders, and one name cannot be both"
                    ));
                }
                None => return Ok(()),
            }
        }
        if let Some(n) = self.app.db.child(&dir, name).map_err(internal)?
            && n.dir
            && crate::s3_db::holds_keys(&self.app.db.conn(), &n.id).map_err(internal)?
        {
            return Err(refused(Refused::Folder));
        }
        Ok(())
    }

    fn check_version(&self, id: &Option<String>) -> S3Result<()> {
        match id.as_deref() {
            None | Some("null") => Ok(()),
            Some(_) => Err(s3_error!(NoSuchVersion, "Buckets here have no versions")),
        }
    }

    async fn read(&self, req: &GetObjectInput, head: bool) -> S3Result<GetObjectOutput> {
        self.check_version(&req.version_id)?;
        refuse_customer_keys(&req.sse_customer_algorithm)?;
        let bucket = self.bucket(&req.bucket)?;
        if let Some(n) = self.marker(&bucket, &req.key)? {
            return Ok(GetObjectOutput {
                body: (!head).then(|| StreamingBlob::from_bytes(Default::default())),
                content_length: Some(0),
                content_type: Some("application/x-directory".into()),
                e_tag: Some(empty_etag()),
                last_modified: Some(time(n.created_at)),
                ..Default::default()
            });
        }
        let Some((_, v)) = self.file(&bucket, &req.key)? else {
            return Err(s3_error!(NoSuchKey, "No such key"));
        };
        let tag = etag(&v);
        Conditions {
            if_match: req.if_match.clone(),
            if_none_match: req.if_none_match.clone(),
            if_modified_since: req.if_modified_since.clone(),
            if_unmodified_since: req.if_unmodified_since.clone(),
        }
        .for_read(&tag, v.created_at)?;
        let range = match (&req.range, req.part_number) {
            (Some(r), _) => Some(r.check(v.size).map_err(|_| {
                let mut e = s3_error!(InvalidRange, "The file is shorter than that");
                let mut h = HeaderMap::new();
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{}", v.size)) {
                    h.insert(header::CONTENT_RANGE, v);
                }
                e.set_headers(h);
                e
            })?),
            // Files are whole here, however they were uploaded.
            (None, Some(1) | None) => None,
            (None, Some(_)) => {
                return Err(custom(
                    "InvalidPartNumber",
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "The file is one part".into(),
                ));
            }
        };
        let (start, end) = range.as_ref().map_or((0, v.size), |r| (r.start, r.end));
        let body = if head {
            None
        } else if start == end {
            Some(StreamingBlob::from_bytes(Default::default()))
        } else {
            let s = drive::open_stream(&self.app, &v.object, start, end)
                .await
                .map_err(|e| {
                    self.app.drive.error(format!("reading {}: {e:#}", v.object));
                    s3_error!(
                        ServiceUnavailable,
                        "This file is on the Storage Box, which cannot be reached right now"
                    )
                })?;
            Some(StreamingBlob::wrap(s))
        };
        let meta = Meta::read(&v);
        Ok(GetObjectOutput {
            body,
            accept_ranges: Some("bytes".into()),
            content_length: Some((end - start) as i64),
            content_range: range.map(|r| format!("bytes {}-{}/{}", r.start, r.end - 1, v.size)),
            content_type: Some(content_type(Some(v.content_type.clone()))),
            e_tag: Some(tag),
            last_modified: Some(time(v.created_at)),
            parts_count: req.part_number.map(|_| 1),
            cache_control: meta.cache_control,
            content_disposition: meta.content_disposition,
            content_encoding: meta.content_encoding,
            content_language: meta.content_language,
            expires: meta.expires,
            metadata: (!meta.user.is_empty()).then(|| meta.user.into_iter().collect()),
            ..Default::default()
        })
    }

    fn copy_source(
        &self,
        source: &CopySource,
        extensions: &axum::http::Extensions,
        when: Conditions,
    ) -> S3Result<(BucketRow, String, Version)> {
        let CopySource::Bucket {
            bucket,
            key,
            version_id,
        } = source
        else {
            return Err(s3_error!(NotImplemented, "Only buckets can be copied from"));
        };
        self.check_version(&version_id.as_deref().map(String::from))?;
        if !extensions
            .get::<AccessKey>()
            .is_some_and(|k| allowed(k, "GetObject", Some(bucket)))
        {
            return Err(s3_error!(
                AccessDenied,
                "This key cannot read the bucket copied from"
            ));
        }
        let b = self.bucket(bucket)?;
        let Some((_, v)) = self.file(&b, key)? else {
            return Err(s3_error!(NoSuchKey, "No such key to copy"));
        };
        when.check(&etag(&v), v.created_at)
            .map_err(|_| refused(Refused::Condition))?;
        Ok((b, key.to_string(), v))
    }

    fn delete(&self, bucket: &BucketRow, key: &str, by: &str) -> S3Result<()> {
        if let Some(n) = self.marker(bucket, key)? {
            self.app.db.set_marker(&n.id, false).map_err(internal)?;
        } else if let Some((n, _)) = self.file(bucket, key)? {
            self.app.db.trash(&n.id, by, now()).map_err(internal)?;
        } else {
            return Ok(());
        }
        drive::changed_by_app(&self.app);
        Ok(())
    }

    fn multi(&self, bucket: &str, key: &str, id: &str) -> S3Result<Multi> {
        self.app
            .db
            .multi(id)
            .map_err(internal)?
            .filter(|m| m.bucket == bucket && m.key == key)
            .ok_or_else(|| s3_error!(NoSuchUpload, "No such upload"))
    }

    /// Takes one part, sealed, here while it fits and on the box otherwise.
    async fn take_part<S, E>(
        &self,
        multi: &Multi,
        number: i32,
        size: u64,
        mut body: S,
        mut sums: Sums,
        trailers: Option<&s3s::TrailingHeaders>,
    ) -> S3Result<(PartRow, Checksum)>
    where
        S: Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        let app = &self.app;
        if !(1..=10_000).contains(&number) {
            return Err(s3_error!(
                InvalidArgument,
                "Part numbers go from 1 to 10000"
            ));
        }
        let bucket = self.bucket(&multi.bucket)?;
        let sealed = crypt::sealed_size(size);
        let (parts, parts_here) = app.db.parts_bytes().map_err(internal)?;
        let d = &app.drive;
        let used = app.db.box_bytes().map_err(internal)?
            + d.inflight.load(std::sync::atomic::Ordering::Relaxed)
            + parts;
        if used + sealed > d.box_limit() {
            crate::alert::drive_blocked(app.clone());
            return Err(drive_error(DriveError::Full("The Drive is full.".into())));
        }
        let folder = app.db.node(&bucket.node).map_err(internal)?;
        if let Some(folder) = folder
            && let Some((left, _)) = crate::drive_web::room(app, &folder).map_err(internal)?
        {
            let mine: u64 = app
                .db
                .parts(&multi.id)
                .map_err(internal)?
                .iter()
                .filter(|p| p.number != number)
                .map(|p| p.size)
                .sum();
            if mine + size > left {
                return Err(drive_error(DriveError::Full(
                    "Not enough room in this bucket.".into(),
                )));
            }
        }
        let _held = drive::hold(app, sealed);

        let file = crate::token(32);
        let (_, unsynced) = app.db.local_bytes().map_err(internal)?;
        let remote = d
            .remote()
            .filter(|_| unsynced + parts_here + sealed > d.local_limit());
        if remote.is_none() && unsynced + parts_here + sealed > d.local_limit() {
            return Err(drive_error(DriveError::Full(
                "Not enough room on the server, and no Storage Box is connected.".into(),
            )));
        }
        let mut unrecorded = Unrecorded {
            app: app.clone(),
            part: None,
        };
        let mut row = PartRow {
            number,
            file: file.clone(),
            remote: remote.is_some(),
            size,
            sealed,
            etag: String::new(),
            created_at: now(),
        };
        let mut sink = match &remote {
            None => {
                let path = part_path(app, &file);
                let f = tokio::fs::File::create(&path).await.map_err(internal)?;
                unrecorded.part = Some(row.clone());
                Sink::Local(f, path)
            }
            Some(r) => Sink::Remote(Box::new(r.writer().await.map_err(|e| {
                d.error(format!("the Storage Box is unreachable: {e:#}"));
                s3_error!(
                    ServiceUnavailable,
                    "The server is full and the Storage Box cannot be reached right now"
                )
            })?)),
        };
        let mut out = Vec::with_capacity(2 << 20);
        let mut sealer = Sealer::new(&d.key, &mut out);
        let mut received = 0;
        let taken = async {
            while let Some(b) = next_piece(&mut body).await? {
                received += b.len() as u64;
                if received > size {
                    break;
                }
                sums.update(&b);
                sealer.push(&b, &mut out);
                if out.len() >= 1 << 20 {
                    sink.write(&out).await.map_err(internal)?;
                    out.clear();
                }
            }
            if received != size {
                return Err(s3_error!(IncompleteBody, "The body is not as announced"));
            }
            let sums = sums.finish(trailers)?;
            sealer.finish(&mut out);
            sink.write(&out).await.map_err(internal)?;
            Ok(sums)
        }
        .await;
        let (md5, checksum) = match taken {
            Ok(t) => t,
            Err(e) => {
                sink.abort().await;
                return Err(e);
            }
        };
        match sink {
            Sink::Local(f, _) => f.sync_all().await.map_err(internal)?,
            Sink::Remote(w) => {
                let r = remote.as_ref().expect("a remote sink has a remote");
                w.commit(&r.cfg.part_path(&file)).await.map_err(internal)?;
                unrecorded.part = Some(row.clone());
            }
        }
        row.etag = md5;
        match app.db.add_part(&multi.id, &row).map_err(internal)? {
            None => Err(s3_error!(NoSuchUpload, "The upload was given up meanwhile")),
            Some(old) => {
                unrecorded.part = None;
                if let Some(old) = old {
                    delete_part(app, &old).await;
                }
                Ok((row, checksum))
            }
        }
    }

    fn list(&self, q: Listing) -> S3Result<Listed> {
        let bucket = self.bucket(q.bucket)?;
        let max = q.max.unwrap_or(1000).clamp(0, 1000) as usize;
        let db = &self.app.db;
        let (items, more) = db
            .list_keys(&bucket.node, q.prefix, q.delimiter, q.after, max)
            .map_err(internal)?;
        let show = |s: &str| if q.encoded { encode(s) } else { s.to_string() };
        let mut contents = Vec::new();
        let mut prefixes = Vec::new();
        for i in &items {
            match i {
                Item::Prefix(p) => prefixes.push(CommonPrefix {
                    prefix: Some(show(p)),
                }),
                Item::Key { key, node } => {
                    let Some(n) = db.node(node).map_err(internal)? else {
                        continue;
                    };
                    let v = match &n.version {
                        Some(v) => db.version(v).map_err(internal)?,
                        None => None,
                    };
                    contents.push(Object {
                        key: Some(show(key)),
                        size: Some(n.size as i64),
                        e_tag: Some(v.as_ref().map_or_else(empty_etag, etag)),
                        last_modified: Some(time(v.map_or(n.created_at, |v| v.created_at))),
                        storage_class: Some(ObjectStorageClass::from_static(
                            ObjectStorageClass::STANDARD,
                        )),
                        ..Default::default()
                    });
                }
            }
        }
        Ok(Listed {
            contents,
            prefixes,
            last: items.last().map(|i| i.text().to_string()).filter(|_| more),
            max: max as i32,
        })
    }
}

/// The MD5 of nothing.
fn empty_etag() -> ETag {
    ETag::Strong("d41d8cd98f00b204e9800998ecf8427e".into())
}

struct Listing<'a> {
    bucket: &'a str,
    prefix: &'a str,
    delimiter: Option<&'a str>,
    after: &'a str,
    max: Option<i32>,
    encoded: bool,
}

struct Listed {
    contents: Vec<Object>,
    prefixes: Vec<CommonPrefix>,
    /// Where the next page starts, if there is one.
    last: Option<String>,
    max: i32,
}

fn is_url(e: &Option<EncodingType>) -> bool {
    e.as_ref().is_some_and(|e| e.as_str() == EncodingType::URL)
}

/// Joins the parts into one file of the Drive.
async fn join(
    app: &Arc<App>,
    m: &Multi,
    node: String,
    parts: &[PartRow],
    put: S3Put,
) -> S3Result<()> {
    let up = Upload {
        folder: node,
        path: m.key.clone(),
        size: parts.iter().map(|p| p.size).sum(),
        content_type: m.content_type.clone(),
        replace: true,
        by: m.added_by.clone(),
        limited: true,
        exact: true,
    };
    let mut s = Session::start(app, up, String::new())
        .await
        .map_err(drive_error)?;
    let d = &app.drive;
    let lost = |e: anyhow::Error| {
        d.error(format!("reading a part of an app's upload: {e:#}"));
        s3_error!(ServiceUnavailable, "A part cannot be read right now")
    };
    for p in parts.iter().filter(|p| p.size > 0) {
        let mut pieces = if p.remote {
            let r = d
                .remote()
                .ok_or_else(|| lost(anyhow::anyhow!("no Storage Box")))?;
            let f = r.open(&r.cfg.part_path(&p.file)).await.map_err(lost)?;
            drive::stream_range(d.key.clone(), f, p.sealed, 0, p.size)
        } else {
            let f = tokio::fs::File::open(part_path(app, &p.file))
                .await
                .map_err(|e| lost(e.into()))?;
            drive::stream_range(d.key.clone(), f, p.sealed, 0, p.size)
        };
        while let Some(piece) = pieces.recv().await {
            let piece = piece.map_err(|e| lost(e.into()))?;
            s.push(&piece).await.map_err(drive_error)?;
        }
    }
    s.s3 = Some(put);
    s.finish().await.map_err(drive_error)?;
    drop_multi(app, &m.id).await.map_err(internal)
}

#[async_trait::async_trait]
impl S3 for Buckets {
    async fn list_buckets(
        &self,
        req: S3Request<ListBucketsInput>,
    ) -> S3Result<S3Response<ListBucketsOutput>> {
        let mut buckets = Vec::new();
        if let Some(k) = req.extensions.get::<AccessKey>()
            && let Ok(b) = self.bucket(&k.bucket)
        {
            buckets.push(Bucket {
                name: Some(b.name),
                creation_date: Some(time(b.created_at)),
                ..Default::default()
            });
        }
        Ok(S3Response::new(ListBucketsOutput {
            buckets: Some(buckets),
            owner: Some(Owner {
                display_name: Some("partage".into()),
                id: Some("partage".into()),
            }),
            ..Default::default()
        }))
    }

    async fn head_bucket(
        &self,
        req: S3Request<HeadBucketInput>,
    ) -> S3Result<S3Response<HeadBucketOutput>> {
        self.bucket(&req.input.bucket)?;
        Ok(S3Response::new(Default::default()))
    }

    /// Apps create their bucket when they start: it is there already.
    async fn create_bucket(
        &self,
        req: S3Request<CreateBucketInput>,
    ) -> S3Result<S3Response<CreateBucketOutput>> {
        let b = self.bucket(&req.input.bucket)?;
        Ok(S3Response::new(CreateBucketOutput {
            location: Some(format!("/{}", b.name)),
            ..Default::default()
        }))
    }

    async fn get_bucket_location(
        &self,
        req: S3Request<GetBucketLocationInput>,
    ) -> S3Result<S3Response<GetBucketLocationOutput>> {
        self.bucket(&req.input.bucket)?;
        Ok(S3Response::new(Default::default()))
    }

    async fn get_bucket_versioning(
        &self,
        req: S3Request<GetBucketVersioningInput>,
    ) -> S3Result<S3Response<GetBucketVersioningOutput>> {
        self.bucket(&req.input.bucket)?;
        Ok(S3Response::new(Default::default()))
    }

    async fn get_object(
        &self,
        req: S3Request<GetObjectInput>,
    ) -> S3Result<S3Response<GetObjectOutput>> {
        Ok(S3Response::new(self.read(&req.input, false).await?))
    }

    /// Files have no tags here; clients ask before copying in parts.
    async fn get_object_tagging(
        &self,
        req: S3Request<GetObjectTaggingInput>,
    ) -> S3Result<S3Response<GetObjectTaggingOutput>> {
        let i = &req.input;
        self.check_version(&i.version_id)?;
        if self.file(&self.bucket(&i.bucket)?, &i.key)?.is_none() {
            return Err(s3_error!(NoSuchKey, "No such key"));
        }
        Ok(S3Response::new(Default::default()))
    }

    async fn head_object(
        &self,
        req: S3Request<HeadObjectInput>,
    ) -> S3Result<S3Response<HeadObjectOutput>> {
        let i = req.input;
        let o = self
            .read(
                &GetObjectInput {
                    bucket: i.bucket,
                    key: i.key,
                    if_match: i.if_match,
                    if_none_match: i.if_none_match,
                    if_modified_since: i.if_modified_since,
                    if_unmodified_since: i.if_unmodified_since,
                    part_number: i.part_number,
                    range: i.range,
                    sse_customer_algorithm: i.sse_customer_algorithm,
                    version_id: i.version_id,
                    ..Default::default()
                },
                true,
            )
            .await?;
        Ok(S3Response::new(HeadObjectOutput {
            accept_ranges: o.accept_ranges,
            content_length: o.content_length,
            content_range: o.content_range,
            content_type: i.response_content_type.or(o.content_type),
            e_tag: o.e_tag,
            last_modified: o.last_modified,
            parts_count: o.parts_count,
            cache_control: i.response_cache_control.or(o.cache_control),
            content_disposition: i.response_content_disposition.or(o.content_disposition),
            content_encoding: i.response_content_encoding.or(o.content_encoding),
            content_language: i.response_content_language.or(o.content_language),
            expires: o.expires,
            metadata: o.metadata,
            ..Default::default()
        }))
    }

    async fn put_object(
        &self,
        mut req: S3Request<PutObjectInput>,
    ) -> S3Result<S3Response<PutObjectOutput>> {
        let by = actor(&req);
        let i = &mut req.input;
        refuse_customer_keys(&i.sse_customer_algorithm)?;
        let bucket = self.bucket(&i.bucket)?;
        let size = announced_size(i.content_length, &i.body)?;
        if let Some(path) = i.key.strip_suffix('/') {
            if size > 0 {
                return Err(s3_error!(
                    InvalidArgument,
                    "A key ending with a slash is a folder: it cannot hold anything"
                ));
            }
            self.check_place(&bucket, &format!("{path}/x"))?;
            let parts: Vec<&str> = path.split('/').collect();
            let db = &self.app.db;
            let dir = db
                .ensure_dirs(&bucket.node, &parts, now())
                .map_err(internal)?;
            db.set_marker(&dir, true).map_err(internal)?;
            drive::changed_by_app(&self.app);
            return Ok(S3Response::new(PutObjectOutput {
                e_tag: Some(empty_etag()),
                ..Default::default()
            }));
        }
        self.check_place(&bucket, &i.key)?;
        let expect = expect(&i.if_match, &i.if_none_match)?;
        let meta = meta_of!(i)?;
        let mut sums = sums_of!(i, &req.headers);
        let up = Upload {
            folder: bucket.node,
            path: i.key.clone(),
            size,
            content_type: content_type(i.content_type.take()),
            replace: true,
            by,
            limited: true,
            exact: true,
        };
        let mut s = Session::start(&self.app, up, String::new())
            .await
            .map_err(drive_error)?;
        let taken = async {
            if let Some(mut body) = i.body.take() {
                while let Some(b) = next_piece(&mut body).await? {
                    sums.update(&b);
                    s.push(&b).await.map_err(drive_error)?;
                }
            }
            if !s.complete() {
                return Err(s3_error!(IncompleteBody, "The body is not as announced"));
            }
            sums.finish(req.trailing_headers.as_ref())
        }
        .await;
        let (md5, checksum) = match taken {
            Ok(t) => t,
            Err(e) => {
                s.abort().await;
                return Err(e);
            }
        };
        s.s3 = Some(S3Put {
            etag: md5.clone(),
            meta,
            expect,
        });
        s.finish().await.map_err(drive_error)?;
        Ok(S3Response::new(with_sums!(
            PutObjectOutput {
                e_tag: Some(ETag::Strong(md5)),
                ..Default::default()
            },
            checksum
        )))
    }

    /// The copy is the same object under another name: nothing is moved.
    async fn copy_object(
        &self,
        mut req: S3Request<CopyObjectInput>,
    ) -> S3Result<S3Response<CopyObjectOutput>> {
        let by = actor(&req);
        let i = &mut req.input;
        refuse_customer_keys(&i.sse_customer_algorithm)?;
        let (from, from_key, v) = self.copy_source(
            &i.copy_source,
            &req.extensions,
            Conditions {
                if_match: i.copy_source_if_match.take(),
                if_none_match: i.copy_source_if_none_match.take(),
                if_modified_since: i.copy_source_if_modified_since.take(),
                if_unmodified_since: i.copy_source_if_unmodified_since.take(),
            },
        )?;
        let bucket = self.bucket(&i.bucket)?;
        let replace = i
            .metadata_directive
            .as_ref()
            .is_some_and(|d| d.as_str() == MetadataDirective::REPLACE);
        if !replace && from.name == bucket.name && from_key == i.key {
            return Err(s3_error!(
                InvalidRequest,
                "Copying a file onto itself changes nothing without new metadata"
            ));
        }
        self.check_place(&bucket, &i.key)?;
        let (meta, content_type) = if replace {
            (meta_of!(i)?, content_type(i.content_type.take()))
        } else {
            (v.s3_meta.clone(), v.content_type.clone())
        };
        let db = &self.app.db;
        let folder = db
            .node(&bucket.node)
            .map_err(internal)?
            .ok_or_else(|| s3_error!(NoSuchBucket, "No such bucket"))?;
        if let Some((left, _)) = crate::drive_web::room(&self.app, &folder).map_err(internal)?
            && v.size > left
        {
            return Err(drive_error(DriveError::Full(
                "Not enough room in this bucket.".into(),
            )));
        }
        let object = db
            .object(&v.object)
            .map_err(internal)?
            .ok_or_else(|| internal(anyhow::anyhow!("a version without its object")))?;
        let crc32 = match v.crc32 {
            Some(c) => c,
            None => crate::zip::file_crc(&self.app, &v.object, v.size)
                .await
                .map_err(internal)?,
        };
        let (folders, name) = split_key(&i.key)?;
        let parent = db
            .ensure_dirs(&bucket.node, &folders, now())
            .map_err(internal)?;
        let tag = etag_of(v.etag.as_deref(), &v.sha256);
        let at = now();
        db.add_file(&NewFile {
            parent: &parent,
            name,
            object: &object.hash,
            sealed: object.sealed,
            size: v.size,
            sha256: &v.sha256,
            crc32,
            content_type: &content_type,
            local: object.local,
            remote: object.remote,
            replace: true,
            added_by: &by,
            now: at,
            s3: Some(&S3Put {
                etag: tag.clone(),
                meta,
                expect: expect(&i.if_match, &i.if_none_match)?,
            }),
        })
        .map_err(|e| drive_error(e.into()))?;
        drive::changed_by_app(&self.app);
        Ok(S3Response::new(CopyObjectOutput {
            copy_object_result: Some(CopyObjectResult {
                e_tag: Some(ETag::Strong(tag)),
                last_modified: Some(time(at)),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn delete_object(
        &self,
        req: S3Request<DeleteObjectInput>,
    ) -> S3Result<S3Response<DeleteObjectOutput>> {
        let i = &req.input;
        self.check_version(&i.version_id)?;
        let bucket = self.bucket(&i.bucket)?;
        if let Some(c) = &i.if_match {
            let when = Conditions {
                if_match: Some(c.clone()),
                if_none_match: None,
                if_modified_since: None,
                if_unmodified_since: None,
            };
            let holds = self
                .file(&bucket, &i.key)?
                .is_some_and(|(_, v)| when.check(&etag(&v), v.created_at).is_ok());
            if !holds {
                return Err(refused(Refused::Condition));
            }
        }
        self.delete(&bucket, &i.key, &actor(&req))?;
        Ok(S3Response::new(Default::default()))
    }

    async fn delete_objects(
        &self,
        req: S3Request<DeleteObjectsInput>,
    ) -> S3Result<S3Response<DeleteObjectsOutput>> {
        let by = actor(&req);
        let bucket = self.bucket(&req.input.bucket)?;
        let quiet = req.input.delete.quiet.unwrap_or(false);
        if req.input.delete.objects.len() > 1000 {
            return Err(s3_error!(MalformedXML, "1000 keys at most"));
        }
        let mut deleted = Vec::new();
        let mut errors = Vec::new();
        for o in req.input.delete.objects {
            let r = self
                .check_version(&o.version_id)
                .and_then(|()| self.delete(&bucket, &o.key, &by));
            match r {
                Ok(()) if quiet => {}
                Ok(()) => deleted.push(DeletedObject {
                    key: Some(o.key),
                    ..Default::default()
                }),
                Err(e) => errors.push(Error {
                    code: Some(e.code().as_str().to_string()),
                    message: e.message().map(String::from),
                    key: Some(o.key),
                    ..Default::default()
                }),
            }
        }
        Ok(S3Response::new(DeleteObjectsOutput {
            deleted: Some(deleted),
            errors: Some(errors),
            ..Default::default()
        }))
    }

    async fn list_objects_v2(
        &self,
        req: S3Request<ListObjectsV2Input>,
    ) -> S3Result<S3Response<ListObjectsV2Output>> {
        let i = req.input;
        let after = match &i.continuation_token {
            Some(t) => URL_SAFE_NO_PAD
                .decode(t)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .ok_or_else(|| s3_error!(InvalidArgument, "Unknown continuation token"))?,
            None => i.start_after.clone().unwrap_or_default(),
        };
        let encoded = is_url(&i.encoding_type);
        let l = self.list(Listing {
            bucket: &i.bucket,
            prefix: i.prefix.as_deref().unwrap_or(""),
            delimiter: i.delimiter.as_deref(),
            after: &after,
            max: i.max_keys,
            encoded,
        })?;
        let show = |s: String| if encoded { encode(&s) } else { s };
        Ok(S3Response::new(ListObjectsV2Output {
            name: Some(i.bucket),
            prefix: Some(show(i.prefix.unwrap_or_default())),
            delimiter: i.delimiter.map(show),
            start_after: i.start_after.map(show),
            encoding_type: i.encoding_type.filter(|_| encoded),
            continuation_token: i.continuation_token,
            max_keys: Some(l.max),
            key_count: Some((l.contents.len() + l.prefixes.len()) as i32),
            is_truncated: Some(l.last.is_some()),
            next_continuation_token: l.last.map(|k| URL_SAFE_NO_PAD.encode(k)),
            contents: Some(l.contents),
            common_prefixes: Some(l.prefixes),
            ..Default::default()
        }))
    }

    async fn list_objects(
        &self,
        req: S3Request<ListObjectsInput>,
    ) -> S3Result<S3Response<ListObjectsOutput>> {
        let i = req.input;
        let encoded = is_url(&i.encoding_type);
        let l = self.list(Listing {
            bucket: &i.bucket,
            prefix: i.prefix.as_deref().unwrap_or(""),
            delimiter: i.delimiter.as_deref(),
            after: i.marker.as_deref().unwrap_or(""),
            max: i.max_keys,
            encoded,
        })?;
        let show = |s: String| if encoded { encode(&s) } else { s };
        Ok(S3Response::new(ListObjectsOutput {
            name: Some(i.bucket),
            prefix: Some(show(i.prefix.unwrap_or_default())),
            delimiter: i.delimiter.map(show),
            marker: Some(show(i.marker.unwrap_or_default())),
            encoding_type: i.encoding_type.filter(|_| encoded),
            max_keys: Some(l.max),
            is_truncated: Some(l.last.is_some()),
            next_marker: l.last.map(show),
            contents: Some(l.contents),
            common_prefixes: Some(l.prefixes),
            ..Default::default()
        }))
    }

    // Uploads in parts.

    async fn create_multipart_upload(
        &self,
        mut req: S3Request<CreateMultipartUploadInput>,
    ) -> S3Result<S3Response<CreateMultipartUploadOutput>> {
        let by = actor(&req);
        let i = &mut req.input;
        refuse_customer_keys(&i.sse_customer_algorithm)?;
        let bucket = self.bucket(&i.bucket)?;
        self.check_place(&bucket, &i.key)?;
        let m = Multi {
            id: crate::token(32),
            bucket: bucket.name,
            key: i.key.clone(),
            content_type: content_type(i.content_type.take()),
            meta: meta_of!(i)?,
            added_by: by,
            created_at: now(),
        };
        self.app.db.add_multi(&m).map_err(internal)?;
        Ok(S3Response::new(CreateMultipartUploadOutput {
            bucket: Some(m.bucket),
            key: Some(m.key),
            upload_id: Some(m.id),
            checksum_algorithm: i.checksum_algorithm.take(),
            checksum_type: i.checksum_type.take(),
            ..Default::default()
        }))
    }

    async fn upload_part(
        &self,
        mut req: S3Request<UploadPartInput>,
    ) -> S3Result<S3Response<UploadPartOutput>> {
        let i = &mut req.input;
        refuse_customer_keys(&i.sse_customer_algorithm)?;
        let m = self.multi(&i.bucket, &i.key, &i.upload_id)?;
        let size = announced_size(i.content_length, &i.body)?;
        let sums = sums_of!(i, &req.headers);
        let body = i
            .body
            .take()
            .unwrap_or_else(|| StreamingBlob::from_bytes(Default::default()));
        let (part, checksum) = self
            .take_part(
                &m,
                i.part_number,
                size,
                body,
                sums,
                req.trailing_headers.as_ref(),
            )
            .await?;
        Ok(S3Response::new(with_sums!(
            UploadPartOutput {
                e_tag: Some(ETag::Strong(part.etag)),
                ..Default::default()
            },
            checksum
        )))
    }

    async fn upload_part_copy(
        &self,
        mut req: S3Request<UploadPartCopyInput>,
    ) -> S3Result<S3Response<UploadPartCopyOutput>> {
        let i = &mut req.input;
        refuse_customer_keys(&i.sse_customer_algorithm)?;
        let m = self.multi(&i.bucket, &i.key, &i.upload_id)?;
        let (_, _, v) = self.copy_source(
            &i.copy_source,
            &req.extensions,
            Conditions {
                if_match: i.copy_source_if_match.take(),
                if_none_match: i.copy_source_if_none_match.take(),
                if_modified_since: i.copy_source_if_modified_since.take(),
                if_unmodified_since: i.copy_source_if_unmodified_since.take(),
            },
        )?;
        let (start, end) = match &i.copy_source_range {
            None => (0, v.size),
            Some(r) => Range::parse(r)
                .ok()
                .and_then(|r| r.check(v.size).ok())
                .map(|r| (r.start, r.end))
                .ok_or_else(|| s3_error!(InvalidRange, "The file is shorter than that"))?,
        };
        let sums = Sums::new(Default::default(), None, &HeaderMap::new());
        let taken = if start == end {
            let nothing = futures_util::stream::empty::<Result<_, std::io::Error>>();
            self.take_part(&m, i.part_number, 0, nothing, sums, None)
                .await
        } else {
            let s = drive::open_stream(&self.app, &v.object, start, end)
                .await
                .map_err(internal)?;
            self.take_part(&m, i.part_number, end - start, Box::pin(s), sums, None)
                .await
        };
        let (part, _) = taken?;
        Ok(S3Response::new(UploadPartCopyOutput {
            copy_part_result: Some(CopyPartResult {
                e_tag: Some(ETag::Strong(part.etag)),
                last_modified: Some(time(part.created_at)),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn complete_multipart_upload(
        &self,
        req: S3Request<CompleteMultipartUploadInput>,
    ) -> S3Result<S3Response<CompleteMultipartUploadOutput>> {
        let i = req.input;
        let bucket = self.bucket(&i.bucket)?;
        let m = self.multi(&i.bucket, &i.key, &i.upload_id)?;
        if !self.joining.lock().unwrap().insert(m.id.clone()) {
            return Err(s3_error!(
                OperationAborted,
                "The parts of this upload are being joined already"
            ));
        }
        let joining = Joining(self.joining.clone(), m.id.clone());
        let mut there: BTreeMap<i32, PartRow> = self
            .app
            .db
            .parts(&m.id)
            .map_err(internal)?
            .into_iter()
            .map(|p| (p.number, p))
            .collect();
        let named = i.multipart_upload.and_then(|u| u.parts).unwrap_or_default();
        if named.is_empty() {
            return Err(s3_error!(MalformedXML, "Name the parts"));
        }
        let mut parts: Vec<PartRow> = Vec::new();
        let mut all = Md5::new();
        for n in named {
            let number = n.part_number.unwrap_or(0);
            if parts.last().is_some_and(|p| p.number >= number) {
                return Err(s3_error!(InvalidPartOrder, "Name the parts in order"));
            }
            let part = there
                .remove(&number)
                .filter(|p| n.e_tag.as_ref().is_none_or(|t| t.value() == p.etag))
                .ok_or_else(|| {
                    S3Error::with_message(
                        S3ErrorCode::InvalidPart,
                        format!("Part {number} was not uploaded, or is another one"),
                    )
                })?;
            for pair in part.etag.as_bytes().chunks(2) {
                let hex = std::str::from_utf8(pair).unwrap_or("0");
                all.update([u8::from_str_radix(hex, 16).unwrap_or(0)]);
            }
            parts.push(part);
        }
        let put = S3Put {
            etag: format!("{}-{}", crypt::hex(&all.finalize()), parts.len()),
            meta: m.meta.clone(),
            expect: expect(&i.if_match, &i.if_none_match)?,
        };
        self.check_place(&bucket, &m.key)?;
        let output = CompleteMultipartUploadOutput {
            bucket: Some(m.bucket.clone()),
            key: Some(m.key.clone()),
            location: Some(format!("/{}/{}", m.bucket, encode(&m.key))),
            e_tag: Some(ETag::Strong(put.etag.clone())),
            ..Default::default()
        };
        // On its own: a client gone meanwhile finds its file there.
        let app = self.app.clone();
        let mut work = tokio::spawn(async move {
            let _joining = joining;
            join(&app, &m, bucket.node, &parts, put).await
        });
        match tokio::time::timeout(JOIN_WAIT, &mut work).await {
            Ok(done) => {
                done.map_err(internal)??;
                Ok(S3Response::new(output))
            }
            Err(_) => Ok(S3Response::new(CompleteMultipartUploadOutput {
                future: Some(Box::pin(async move {
                    work.await.map_err(internal)??;
                    Ok(output)
                })),
                ..Default::default()
            })),
        }
    }

    async fn abort_multipart_upload(
        &self,
        req: S3Request<AbortMultipartUploadInput>,
    ) -> S3Result<S3Response<AbortMultipartUploadOutput>> {
        let i = req.input;
        let m = self.multi(&i.bucket, &i.key, &i.upload_id)?;
        if self.joining.lock().unwrap().contains(&m.id) {
            return Err(s3_error!(
                OperationAborted,
                "The parts of this upload are being joined"
            ));
        }
        drop_multi(&self.app, &m.id).await.map_err(internal)?;
        Ok(S3Response::new(Default::default()))
    }

    async fn list_parts(
        &self,
        req: S3Request<ListPartsInput>,
    ) -> S3Result<S3Response<ListPartsOutput>> {
        let i = req.input;
        let m = self.multi(&i.bucket, &i.key, &i.upload_id)?;
        let max = i.max_parts.unwrap_or(1000).clamp(1, 1000);
        let after = i.part_number_marker.unwrap_or(0);
        let mut parts: Vec<PartRow> = self
            .app
            .db
            .parts(&m.id)
            .map_err(internal)?
            .into_iter()
            .filter(|p| p.number > after)
            .collect();
        let more = parts.len() > max as usize;
        parts.truncate(max as usize);
        Ok(S3Response::new(ListPartsOutput {
            bucket: Some(m.bucket),
            key: Some(m.key),
            upload_id: Some(m.id),
            max_parts: Some(max),
            part_number_marker: i.part_number_marker,
            is_truncated: Some(more),
            next_part_number_marker: parts.last().map(|p| p.number).filter(|_| more),
            parts: Some(
                parts
                    .into_iter()
                    .map(|p| Part {
                        part_number: Some(p.number),
                        size: Some(p.size as i64),
                        e_tag: Some(ETag::Strong(p.etag)),
                        last_modified: Some(time(p.created_at)),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }))
    }

    async fn list_multipart_uploads(
        &self,
        req: S3Request<ListMultipartUploadsInput>,
    ) -> S3Result<S3Response<ListMultipartUploadsOutput>> {
        let i = req.input;
        let encoded = is_url(&i.encoding_type);
        let show = |s: String| if encoded { encode(&s) } else { s };
        let max = i.max_uploads.unwrap_or(1000).clamp(1, 1000);
        let prefix = i.prefix.unwrap_or_default();
        let after = (
            i.key_marker.clone().unwrap_or_default(),
            i.upload_id_marker.clone(),
        );
        let mut found: Vec<Multi> = self
            .app
            .db
            .multis(&i.bucket)
            .map_err(internal)?
            .into_iter()
            .filter(|m| m.key.starts_with(&prefix))
            .filter(|m| {
                m.key > after.0
                    || (m.key == after.0 && after.1.as_ref().is_some_and(|id| m.id > *id))
            })
            .collect();
        let more = found.len() > max as usize;
        found.truncate(max as usize);
        let last = found.last().filter(|_| more).cloned();
        Ok(S3Response::new(ListMultipartUploadsOutput {
            bucket: Some(i.bucket),
            prefix: Some(show(prefix)),
            key_marker: i.key_marker.map(show),
            upload_id_marker: i.upload_id_marker,
            encoding_type: i.encoding_type.filter(|_| encoded),
            max_uploads: Some(max),
            is_truncated: Some(more),
            next_key_marker: last.as_ref().map(|m| show(m.key.clone())),
            next_upload_id_marker: last.map(|m| m.id),
            uploads: Some(
                found
                    .into_iter()
                    .map(|m| MultipartUpload {
                        key: Some(show(m.key)),
                        upload_id: Some(m.id),
                        initiated: Some(time(m.created_at)),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_beside_the_public_one() {
        let beside = |u| url_beside(u);
        assert_eq!(
            beside("https://files.example.com").as_deref(),
            Some("https://s3.files.example.com")
        );
        assert_eq!(
            beside("http://files.test:8080").as_deref(),
            Some("http://s3.files.test:8080")
        );
        for no in [
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "https://example.com/files",
        ] {
            assert_eq!(beside(no), None, "{no}");
        }
    }
}
