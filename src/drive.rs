//! The Drive's storage: uploads are sealed as they stream in (see `crypt`),
//! kept on this server while they fit in the space allowed for it, and copied
//! to the Storage Box by the sync loop (`sync`). A file too big for this
//! server goes straight to the box. Downloads open only the records a request
//! needs, from wherever the object is.

use crate::{
    App, alert,
    crypt::{self, Key, Opener, RECORD, Sealer},
    drive_db::{self, NewFile, Node, Refused, S3Put},
    html, now,
    remote::{BoxConfig, Remote},
    replique,
};
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use russh::keys::ssh_key::PrivateKey;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::SeekFrom,
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Instant,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, AsyncWriteExt};

pub const DEFAULT_BOX_LIMIT: u64 = 100_000_000_000;
pub const DEFAULT_LOCAL_LIMIT: u64 = 5_000_000_000;

#[derive(Default)]
pub struct Status {
    pub last_error: Option<(i64, String)>,
    /// When, how many problems, what was checked.
    pub last_check: Option<(i64, usize, String)>,
    pub last_manifest: Option<i64>,
}

pub struct Drive {
    pub key: Key,
    pub ssh_key: PrivateKey,
    /// `PARTAGE_DATA/drive`.
    pub dir: PathBuf,
    pub remote: RwLock<Option<Arc<Remote>>>,
    /// Wakes the sync loop.
    pub wake: tokio::sync::Notify,
    /// The last change to the tree, for the manifest's quiet period.
    pub last_change: Mutex<Option<Instant>>,
    /// The first change by an app no manifest has yet: those wait longer.
    pub app_change: Mutex<Option<Instant>>,
    pub box_limit: AtomicU64,
    pub local_limit: AtomicU64,
    /// Sealed bytes of uploads in progress.
    pub inflight: AtomicU64,
    /// Uploads in progress through links: the folders they count against.
    pending: Mutex<HashMap<u64, (Vec<String>, u64)>>,
    /// Uploads that can be continued, by id.
    sessions: Mutex<HashMap<String, Shared>>,
    pub runs: replique::Runs,
    pub status: Mutex<Status>,
}

impl Drive {
    pub fn open(data: &std::path::Path, db: &crate::db::Db) -> anyhow::Result<Self> {
        let dir = data.join("drive");
        std::fs::create_dir_all(dir.join("objects"))?;
        std::fs::create_dir_all(dir.join("parts"))?;
        let key = Key::load_or_create(&dir.join("key"))?;
        let ssh_key = crate::remote::load_or_create_key(&dir.join("ssh_ed25519"))?;
        let setting = |k: &str, default: u64| {
            db.setting(k)
                .ok()
                .flatten()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let remote = match db.setting("drive_box")? {
            Some(json) => match serde_json::from_str::<BoxConfig>(&json) {
                Ok(cfg) => Some(Arc::new(Remote::new(cfg, ssh_key.clone()))),
                Err(e) => {
                    tracing::error!("the saved Storage Box settings do not read: {e}");
                    None
                }
            },
            None => None,
        };
        let dirty = db.setting("drive_dirty")?.is_some();
        Ok(Self {
            key,
            ssh_key,
            dir,
            remote: RwLock::new(remote),
            wake: Default::default(),
            last_change: Mutex::new(dirty.then(Instant::now)),
            app_change: Default::default(),
            box_limit: AtomicU64::new(setting("drive_box_limit", DEFAULT_BOX_LIMIT)),
            local_limit: AtomicU64::new(setting("drive_local_limit", DEFAULT_LOCAL_LIMIT)),
            inflight: AtomicU64::new(0),
            pending: Default::default(),
            sessions: Default::default(),
            runs: Default::default(),
            status: Default::default(),
        })
    }

    pub fn remote(&self) -> Option<Arc<Remote>> {
        self.remote.read().unwrap().clone()
    }

    pub fn object_path(&self, hash: &str) -> PathBuf {
        self.dir.join("objects").join(&hash[..2]).join(hash)
    }

    pub fn box_limit(&self) -> u64 {
        self.box_limit.load(Relaxed)
    }

    pub fn local_limit(&self) -> u64 {
        self.local_limit.load(Relaxed)
    }

    pub fn error(&self, msg: String) {
        tracing::error!("drive: {msg}");
        self.status.lock().unwrap().last_error = Some((now(), msg));
    }
}

/// The tree changed: a manifest is due, and the sync loop should look.
pub fn changed(app: &App) {
    *app.drive.last_change.lock().unwrap() = Some(Instant::now());
    if let Err(e) = app.db.set_setting("drive_dirty", "1") {
        tracing::error!("marking the Drive changed: {e:#}");
    }
    app.drive.wake.notify_one();
}

/// An app changed its bucket. Apps change things all day long, and a manifest
/// lists the whole tree: the sync loop writes one an hour for them at most.
pub fn changed_by_app(app: &App) {
    let first = {
        let mut c = app.drive.app_change.lock().unwrap();
        let first = c.is_none();
        c.get_or_insert_with(Instant::now);
        first
    };
    if first && let Err(e) = app.db.set_setting("drive_dirty", "1") {
        tracing::error!("marking the Drive changed: {e:#}");
    }
}

/// A part of an app's key, which is kept to the letter or refused.
pub fn check_key_part(part: &str) -> Result<(), String> {
    if part.is_empty() || part == "." || part == ".." {
        return Err("Keys cannot have empty, “.” or “..” parts between slashes.".into());
    }
    if part.contains('\\') || part.chars().any(char::is_control) {
        return Err("Keys cannot contain backslashes or control characters.".into());
    }
    if part.len() > 255 {
        return Err("Each part of a key between slashes can be 255 bytes at most.".into());
    }
    Ok(())
}

/// A name for a file or folder, or why it cannot be one.
pub fn check_name(raw: &str) -> Result<String, String> {
    let name: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    if name.is_empty() || name == "." || name == ".." {
        return Err("A name cannot be empty, “.” or “..”.".into());
    }
    if name.contains('/') || name.contains('\\') {
        return Err("A name cannot contain / or \\.".into());
    }
    if name.len() > 255 {
        return Err("That name is too long (255 bytes at most).".into());
    }
    Ok(name)
}

pub enum DriveError {
    Bad(String),
    Full(String),
    Gone(String),
    Unavailable(String),
    /// An app's file cannot take its place.
    Refused(Refused),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for DriveError {
    fn from(e: anyhow::Error) -> Self {
        match e.downcast::<Refused>() {
            Ok(r) => Self::Refused(r),
            Err(e) => Self::Internal(e),
        }
    }
}

impl From<std::io::Error> for DriveError {
    fn from(e: std::io::Error) -> Self {
        Self::Internal(e.into())
    }
}

impl DriveError {
    /// The status and the message for the person uploading.
    pub fn parts(self) -> (StatusCode, String) {
        match self {
            Self::Bad(m) => (StatusCode::BAD_REQUEST, m),
            Self::Full(m) => (StatusCode::INSUFFICIENT_STORAGE, m),
            Self::Gone(m) => (StatusCode::GONE, m),
            Self::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m),
            Self::Refused(r) => (StatusCode::CONFLICT, r.to_string()),
            Self::Internal(e) => {
                tracing::error!("drive: {e:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Something went wrong on the server.".into(),
                )
            }
        }
    }
}

impl IntoResponse for DriveError {
    fn into_response(self) -> Response {
        self.parts().into_response()
    }
}

/// An upload into the Drive.
pub struct Upload {
    pub folder: String,
    /// The file's path under `folder`: `name`, or `a/b/name` for a folder
    /// dropped whole.
    pub path: String,
    /// Announced by the browser, so the space is checked before any byte.
    pub size: u64,
    pub content_type: String,
    /// A new version of a file of the same name (the admin), or the next free
    /// name (links).
    pub replace: bool,
    pub by: String,
    /// Folder size limits apply (uploads through links, and by apps).
    pub limited: bool,
    /// `path` is an app's key: kept to the letter, or refused.
    pub exact: bool,
}

/// Removes an upload from the counts when it ends, however it ends.
pub(crate) struct InFlight {
    app: Arc<App>,
    sealed: u64,
    id: u64,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.app.drive.inflight.fetch_sub(self.sealed, Relaxed);
        self.app.drive.pending.lock().unwrap().remove(&self.id);
    }
}

/// Counts `sealed` bytes as being written until the result is dropped.
pub(crate) fn hold(app: &Arc<App>, sealed: u64) -> InFlight {
    app.drive.inflight.fetch_add(sealed, Relaxed);
    InFlight {
        app: app.clone(),
        sealed,
        id: rand::random(),
    }
}

pub(crate) enum Sink {
    Local(tokio::fs::File, PathBuf),
    Remote(Box<crate::remote::RemoteWriter>),
}

impl Sink {
    pub(crate) async fn write(&mut self, buf: &[u8]) -> anyhow::Result<()> {
        match self {
            Self::Local(f, _) => Ok(f.write_all(buf).await?),
            Self::Remote(w) => w.write(buf).await,
        }
    }

    pub(crate) async fn abort(self) {
        match self {
            Self::Local(f, p) => {
                drop(f);
                let _ = tokio::fs::remove_file(p).await;
            }
            Self::Remote(w) => w.abort().await,
        }
    }
}

/// How long an upload waits for its next piece before it is dropped.
pub const SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// How long a piece may stall before its request gives up (the upload stays,
/// to be resumed).
pub(crate) const PIECE_STALL: std::time::Duration = std::time::Duration::from_secs(60);

/// An upload in progress: the space is held for it, its object is being
/// sealed into its sink, and it can be continued piece by piece from where
/// it stopped (`received`) until it is whole.
pub struct Session {
    app: Arc<App>,
    /// `admin`, or `link:<token>`: only who started it may continue it.
    pub owner: String,
    up: Upload,
    folder: String,
    parts: Vec<String>,
    name: String,
    sealed: u64,
    sink: Option<Sink>,
    sealer: Option<Sealer>,
    out: Vec<u8>,
    plain_hash: Sha256,
    crc: crc32fast::Hasher,
    pub received: u64,
    pub last_seen: Instant,
    remote: Option<Arc<Remote>>,
    _inflight: InFlight,
    run: Option<replique::RunGuard>,
    /// Set for a file an app stores, before `finish`: it takes exactly the
    /// name asked for, with these.
    pub s3: Option<S3Put>,
}

/// A session dropped midway (the client went away) leaves no file behind; on
/// the box, the sync loop cleans up.
impl Drop for Session {
    fn drop(&mut self) {
        if let Some(Sink::Local(_, path)) = &self.sink {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Session {
    pub fn size(&self) -> u64 {
        self.up.size
    }

    /// Checks the names and the space, holds the space, and opens where the
    /// object goes.
    pub async fn start(app: &Arc<App>, up: Upload, owner: String) -> Result<Session, DriveError> {
        let Some(folder) = app.db.node(&up.folder)? else {
            return Err(DriveError::Gone("That folder no longer exists.".into()));
        };
        if !folder.dir || folder.trashed_at.is_some() {
            return Err(DriveError::Gone("That folder no longer exists.".into()));
        }
        let mut parts = Vec::new();
        for p in up.path.split('/').filter(|p| !p.is_empty()) {
            parts.push(if up.exact {
                check_key_part(p).map_err(DriveError::Bad)?;
                p.to_string()
            } else {
                check_name(p).map_err(DriveError::Bad)?
            });
        }
        let Some(name) = parts.pop() else {
            return Err(DriveError::Bad("The file has no name.".into()));
        };
        let sealed = crypt::sealed_size(up.size);
        let d = &app.drive;

        // The box's limit, counting uploads in progress.
        let box_used = app.db.box_bytes()? + d.inflight.load(Relaxed);
        if box_used + sealed > d.box_limit() {
            alert::drive_blocked(app.clone());
            return Err(DriveError::Full(format!(
                "The Drive is full: {} of {} used.",
                html::fmt_bytes(box_used),
                html::fmt_bytes(d.box_limit())
            )));
        }
        let ancestry = app.db.ancestry(&folder.id)?;
        if up.limited {
            let pending = d.pending.lock().unwrap();
            for a in ancestry.iter().filter(|a| a.limit_bytes.is_some()) {
                let limit = a.limit_bytes.unwrap_or(0);
                let busy: u64 = pending
                    .values()
                    .filter(|(folders, _)| folders.contains(&a.id))
                    .map(|(_, n)| n)
                    .sum();
                let used = app.db.tree_size(&a.id)? + busy;
                if used + up.size > limit {
                    return Err(DriveError::Full(format!(
                        "Not enough room in this folder: {} of {} used, {} left.",
                        html::fmt_bytes(used),
                        html::fmt_bytes(limit),
                        html::fmt_bytes(limit.saturating_sub(used))
                    )));
                }
            }
        }
        let id = rand::random();
        d.pending.lock().unwrap().insert(
            id,
            (ancestry.iter().map(|a| a.id.clone()).collect(), up.size),
        );
        d.inflight.fetch_add(sealed, Relaxed);
        let inflight = InFlight {
            app: app.clone(),
            sealed,
            id,
        };

        // Here while it fits, counting what is not on the box yet; otherwise
        // straight to the box.
        let remote = d.remote();
        let (_, unsynced) = app.db.local_bytes()?;
        let fits_here = unsynced + sealed <= d.local_limit();
        let (sink, run) = match (&remote, fits_here) {
            (_, true) => {
                let tmp = crate::store::tmp_dir(app).join(crate::token(16));
                (Sink::Local(tokio::fs::File::create(&tmp).await?, tmp), None)
            }
            (Some(r), false) => {
                let run = replique::begin(app);
                match r.writer().await {
                    Ok(w) => (Sink::Remote(Box::new(w)), Some(run)),
                    Err(e) => {
                        d.error(format!("the Storage Box is unreachable: {e:#}"));
                        return Err(DriveError::Unavailable(
                            "This file is too big for the server and the Storage Box cannot be reached right now: try again later.".into(),
                        ));
                    }
                }
            }
            (None, false) => {
                return Err(DriveError::Full(format!(
                    "Without a Storage Box, the Drive keeps files on this server only, and this one does not fit in the {} allowed for it.",
                    html::fmt_bytes(d.local_limit())
                )));
            }
        };
        let mut out = Vec::with_capacity(2 << 20);
        let sealer = Sealer::new(&d.key, &mut out);
        Ok(Session {
            app: app.clone(),
            owner,
            folder: folder.id,
            parts,
            name,
            sealed,
            sink: Some(sink),
            sealer: Some(sealer),
            out,
            plain_hash: Sha256::new(),
            crc: crc32fast::Hasher::new(),
            received: 0,
            last_seen: Instant::now(),
            remote: if run.is_some() { remote } else { None },
            _inflight: inflight,
            run,
            up,
            s3: None,
        })
    }

    /// Takes the next bytes of the file.
    pub async fn push(&mut self, chunk: &[u8]) -> Result<(), DriveError> {
        self.last_seen = Instant::now();
        if self.received + chunk.len() as u64 > self.up.size {
            return Err(DriveError::Bad("The file is bigger than announced.".into()));
        }
        let (Some(sealer), Some(sink)) = (self.sealer.as_mut(), self.sink.as_mut()) else {
            return Err(DriveError::Gone(
                "This upload was dropped: start it again.".into(),
            ));
        };
        self.plain_hash.update(chunk);
        self.crc.update(chunk);
        sealer.push(chunk, &mut self.out);
        if self.out.len() >= 1 << 20 {
            if let Err(e) = sink.write(&self.out).await {
                // The sink is broken: what it holds cannot be continued.
                self.drop_sink().await;
                return Err(e.into());
            }
            self.out.clear();
        }
        self.received += chunk.len() as u64;
        Ok(())
    }

    /// Takes a request body, piece by piece, until it ends or stalls. What
    /// arrived before a break stays received.
    pub async fn push_body(&mut self, body: Body) -> Result<(), DriveError> {
        let mut stream = body.into_data_stream();
        loop {
            let next = tokio::time::timeout(PIECE_STALL, stream.next())
                .await
                .map_err(|_| DriveError::Bad("The upload stalled.".into()))?;
            match next {
                Some(Ok(chunk)) => self.push(&chunk).await?,
                Some(Err(e)) => return Err(DriveError::Bad(format!("upload interrupted: {e}"))),
                None => return Ok(()),
            }
        }
    }

    async fn drop_sink(&mut self) {
        self.sealer = None;
        if let Some(sink) = self.sink.take() {
            sink.abort().await;
        }
    }

    pub async fn abort(mut self) {
        self.drop_sink().await;
    }

    pub fn complete(&self) -> bool {
        self.received == self.up.size
    }

    /// Seals the end, puts the object in place and the file in the tree.
    pub async fn finish(mut self) -> Result<Node, DriveError> {
        if !self.complete() {
            return Err(DriveError::Bad("The upload was cut off.".into()));
        }
        let (Some(sealer), Some(mut sink)) = (self.sealer.take(), self.sink.take()) else {
            return Err(DriveError::Gone(
                "This upload was dropped: start it again.".into(),
            ));
        };
        let app = self.app.clone();
        let d = &app.drive;
        let hash = sealer.finish(&mut self.out);
        if let Err(e) = sink.write(&self.out).await {
            sink.abort().await;
            return Err(e.into());
        }
        let (local, remote_ok) = match sink {
            Sink::Local(f, tmp) => {
                f.sync_all().await?;
                drop(f);
                let dest = d.object_path(&hash);
                tokio::fs::create_dir_all(dest.parent().unwrap()).await?;
                tokio::fs::rename(&tmp, &dest).await?;
                (true, false)
            }
            Sink::Remote(w) => {
                let r = self.remote.as_ref().expect("a remote sink has a remote");
                w.commit(&r.cfg.object_path(&hash)).await?;
                if let Some(run) = &self.run {
                    run.added(1, self.sealed);
                }
                (false, true)
            }
        };
        let parent = app.db.ensure_dirs(
            &self.folder,
            &self.parts.iter().map(String::as_str).collect::<Vec<_>>(),
            now(),
        )?;
        let crc = std::mem::take(&mut self.crc).finalize();
        let node = app.db.add_file(&NewFile {
            parent: &parent,
            name: &self.name,
            object: &hash,
            sealed: self.sealed,
            size: self.up.size,
            sha256: &crypt::hex(&std::mem::take(&mut self.plain_hash).finalize()),
            crc32: crc,
            content_type: &self.up.content_type,
            local,
            remote: remote_ok,
            replace: self.up.replace,
            added_by: &self.up.by,
            now: now(),
            s3: self.s3.as_ref(),
        });
        let node = match node {
            Ok(n) => n,
            // Nothing will ever use the object: do not leave it uncounted.
            Err(e) => {
                if local {
                    let _ = tokio::fs::remove_file(d.object_path(&hash)).await;
                } else if let Some(r) = &self.remote {
                    let _ = r.remove(&r.cfg.object_path(&hash)).await;
                }
                return Err(e.into());
            }
        };
        tracing::info!(
            "drive: stored {} ({}, {})",
            node.name,
            html::fmt_bytes(self.up.size),
            if local {
                "on this server"
            } else {
                "on the Storage Box"
            }
        );
        if self.s3.is_some() {
            changed_by_app(&app);
        } else {
            changed(&app);
        }
        let app2 = app.clone();
        tokio::spawn(async move { alert::check_drive_usage(&app2).await });
        Ok(node)
    }
}

/// A whole upload in one request (scripts, `curl -T`).
pub async fn receive(app: &Arc<App>, up: Upload, body: Body) -> Result<Node, DriveError> {
    let mut s = Session::start(app, up, String::new()).await?;
    if let Err(e) = s.push_body(body).await {
        s.abort().await;
        return Err(e);
    }
    s.finish().await
}

pub type Shared = Arc<tokio::sync::Mutex<Session>>;

/// Keeps an upload to be continued; returns its id.
pub fn keep(app: &App, s: Session) -> String {
    let id = crate::token(24);
    app.drive
        .sessions
        .lock()
        .unwrap()
        .insert(id.clone(), Arc::new(tokio::sync::Mutex::new(s)));
    id
}

pub fn session(app: &App, id: &str) -> Option<Shared> {
    app.drive.sessions.lock().unwrap().get(id).cloned()
}

pub fn forget(app: &App, id: &str) -> Option<Shared> {
    app.drive.sessions.lock().unwrap().remove(id)
}

/// Drops uploads nobody continued for a day.
pub async fn sweep_sessions(app: &App) {
    let idle: Vec<(String, Shared)> = app
        .drive
        .sessions
        .lock()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (id, s) in idle {
        let stale = match s.try_lock() {
            Ok(g) => g.last_seen.elapsed() > SESSION_IDLE,
            Err(_) => false,
        };
        if stale && let Some(s) = forget(app, &id) {
            tracing::info!("drive: dropping an upload left unfinished for a day");
            if let Ok(m) = Arc::try_unwrap(s) {
                m.into_inner().abort().await;
            }
        }
    }
}

/// Types a browser shows itself without running anything.
fn viewable(content_type: &str) -> bool {
    let t = content_type.split(';').next().unwrap_or("").trim();
    matches!(
        t,
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/avif"
            | "application/pdf"
            | "text/plain"
    ) || t.starts_with("video/")
        || t.starts_with("audio/")
}

/// `bytes=a-b`, `bytes=a-` or `bytes=-n`, one range only.
fn parse_range(h: &str, size: u64) -> Option<(u64, u64)> {
    let spec = h.strip_prefix("bytes=")?;
    if spec.contains(',') || size == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            (size.saturating_sub(n), size)
        }
        (a, "") => (a.parse().ok()?, size),
        (a, b) => (
            a.parse().ok()?,
            b.parse::<u64>().ok()?.saturating_add(1).min(size),
        ),
    };
    (start < end && start < size).then_some((start, end))
}

/// The bytes a request wants: a range (`partial`), or all of it when it
/// asks for none, or when its `If-Range` names something that changed since.
pub fn wanted_range(
    headers: &HeaderMap,
    size: u64,
    etag: &str,
) -> Result<(u64, u64, bool), Response> {
    let still_same = headers
        .get(header::IF_RANGE)
        .and_then(|h| h.to_str().ok())
        .is_none_or(|v| v.trim() == etag);
    let range = headers
        .get(header::RANGE)
        .and_then(|h| h.to_str().ok())
        .filter(|_| still_same)
        .map(|h| parse_range(h, size));
    match range {
        Some(Some((s, e))) => Ok((s, e, true)),
        Some(None) if size > 0 => Err((
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{size}"))],
        )
            .into_response()),
        _ => Ok((0, size, false)),
    }
}

/// A file (or one of its versions) for a browser, ranges included.
pub async fn serve(
    app: &Arc<App>,
    version: &drive_db::Version,
    name: &str,
    headers: &HeaderMap,
    head: bool,
    inline: bool,
) -> Response {
    let size = version.size;
    let tag = format!("\"v-{}\"", version.id);
    let (start, end, partial) = match wanted_range(headers, size, &tag) {
        Ok(r) => r,
        Err(res) => return res,
    };
    let body = if head || start == end {
        Body::empty()
    } else {
        match open_range(app, &version.object, start, end).await {
            Ok(b) => b,
            Err(e) => {
                app.drive
                    .error(format!("reading {}: {e:#}", version.object));
                return html::message(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Not available right now",
                    "This file is on the Storage Box, which cannot be reached right now. Try again in a moment.",
                );
            }
        }
    };
    let mut res = Response::new(body);
    if partial {
        *res.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    let h = res.headers_mut();
    let ct = if version.content_type.is_empty() {
        "application/octet-stream"
    } else {
        &version.content_type
    };
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(ct).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    h.insert(header::CONTENT_LENGTH, (end - start).into());
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(v) = HeaderValue::from_str(&tag) {
        h.insert(header::ETAG, v);
    }
    if partial && let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{}/{size}", end - 1)) {
        h.insert(header::CONTENT_RANGE, v);
    }
    let inline = inline && viewable(ct);
    if let Ok(v) = HeaderValue::from_str(&crate::store::disposition(name, inline)) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    res
}

/// The plain bytes `start..end` of an object, from this server's copy if
/// there is one, else from the box.
pub async fn open_range(app: &Arc<App>, hash: &str, start: u64, end: u64) -> anyhow::Result<Body> {
    Ok(Body::from_stream(open_stream(app, hash, start, end).await?))
}

pub(crate) type Pieces = tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>;

/// The same, as a stream.
pub async fn open_stream(
    app: &Arc<App>,
    hash: &str,
    start: u64,
    end: u64,
) -> anyhow::Result<impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + Sync + use<>>
{
    Ok(tokio_stream_from(open_pieces(app, hash, start, end).await?))
}

pub(crate) async fn open_pieces(
    app: &Arc<App>,
    hash: &str,
    start: u64,
    end: u64,
) -> anyhow::Result<Pieces> {
    let d = &app.drive;
    let obj = app
        .db
        .object(hash)?
        .ok_or_else(|| anyhow::anyhow!("unknown object"))?;
    d_touch(app, hash);
    if obj.local {
        match tokio::fs::File::open(d.object_path(hash)).await {
            Ok(f) => return Ok(stream_range(d.key.clone(), f, obj.sealed, start, end)),
            Err(e) => {
                tracing::error!("drive: local copy of {hash} missing: {e}");
                app.db.set_object_place(hash, false, obj.remote)?;
            }
        }
    }
    let r = d
        .remote()
        .ok_or_else(|| anyhow::anyhow!("no Storage Box and no local copy"))?;
    let f = r.open(&r.cfg.object_path(hash)).await?;
    Ok(stream_range(d.key.clone(), f, obj.sealed, start, end))
}

fn d_touch(app: &App, hash: &str) {
    app.db.touch_object(hash, now());
}

/// Opens the records holding `start..end` (not empty) of a sealed file.
pub(crate) fn stream_range<R>(key: Key, reader: R, sealed: u64, start: u64, end: u64) -> Pieces
where
    R: AsyncRead + AsyncSeek + Unpin + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    tokio::spawn(async move {
        if let Err(e) = pump(key, reader, sealed, start, end, &tx).await {
            tracing::error!("drive: download failed: {e:#}");
            let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
        }
    });
    rx
}

fn tokio_stream_from(
    mut rx: Pieces,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + Sync {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

async fn pump<R: AsyncRead + AsyncSeek + Unpin>(
    key: Key,
    mut r: R,
    sealed: u64,
    start: u64,
    end: u64,
    tx: &tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
) -> anyhow::Result<()> {
    let mut header = [0u8; crypt::HEADER as usize];
    r.read_exact(&mut header).await?;
    let o = Opener::new(&key, &header, sealed)?;
    let first = start / RECORD;
    let last = (end - 1) / RECORD;
    let (pos, _) = o.record_span(first);
    r.seek(SeekFrom::Start(pos)).await?;
    let mut buf = Vec::with_capacity((RECORD + crypt::TAG) as usize);
    for i in first..=last {
        let (_, len) = o.record_span(i);
        buf.resize(len, 0);
        r.read_exact(&mut buf).await?;
        o.open(i, &mut buf)?;
        let rs = i * RECORD;
        let a = (start.max(rs) - rs) as usize;
        let b = (end.min(rs + buf.len() as u64) - rs) as usize;
        if tx
            .send(Ok(Bytes::copy_from_slice(&buf[a..b])))
            .await
            .is_err()
        {
            // The browser went away.
            return Ok(());
        }
    }
    Ok(())
}

/// Saves the box settings and starts using them.
pub fn set_box(app: &App, cfg: Option<BoxConfig>) -> anyhow::Result<()> {
    match &cfg {
        Some(c) => app
            .db
            .set_setting("drive_box", &serde_json::to_string(c)?)?,
        None => app.db.delete_setting("drive_box")?,
    }
    *app.drive.remote.write().unwrap() =
        cfg.map(|c| Arc::new(Remote::new(c, app.drive.ssh_key.clone())));
    app.drive.wake.notify_one();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 100)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 1000)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 1000)));
        assert_eq!(parse_range("bytes=990-2000", 1000), Some((990, 1000)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=0-1,5-6", 1000), None);
        assert_eq!(parse_range("items=0-1", 1000), None);
    }

    #[test]
    fn names() {
        assert_eq!(check_name("  a b.txt "), Ok("a b.txt".into()));
        assert!(check_name("..").is_err());
        assert!(check_name("a/b").is_err());
        assert!(check_name("").is_err());
    }
}
