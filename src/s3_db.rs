//! Apps' buckets: each is a folder of the Drive, with access keys, and the
//! uploads in parts under way. Also lists a bucket's keys in S3's order.

use crate::db::Db;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS s3_buckets (
    name TEXT PRIMARY KEY,
    node TEXT NOT NULL UNIQUE,
    public INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS s3_keys (
    id TEXT PRIMARY KEY,
    secret TEXT NOT NULL,
    bucket TEXT NOT NULL,
    label TEXT NOT NULL,
    read_only INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_used INTEGER
);
CREATE TABLE IF NOT EXISTS s3_multis (
    id TEXT PRIMARY KEY,
    bucket TEXT NOT NULL,
    key TEXT NOT NULL,
    content_type TEXT NOT NULL,
    meta TEXT,
    added_by TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS s3_parts (
    multi TEXT NOT NULL,
    number INTEGER NOT NULL,
    file TEXT NOT NULL UNIQUE,
    remote INTEGER NOT NULL,
    size INTEGER NOT NULL,
    sealed INTEGER NOT NULL,
    etag TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (multi, number)
);
";

/// `app`: everything in a bucket whose folder is not itself in the trash.
pub const IN_BUCKETS: &str = "WITH RECURSIVE app(id) AS (\
     SELECT n.id FROM drive_nodes n JOIN s3_buckets b ON n.parent = b.node \
     JOIN drive_nodes f ON f.id = b.node WHERE f.trashed_at IS NULL \
     UNION SELECT n.id FROM drive_nodes n JOIN app ON n.parent = app.id)";

pub fn in_bucket(conn: &Connection, node: &str) -> Result<bool> {
    Ok(conn.query_row(
        "WITH RECURSIVE up(id) AS (SELECT parent FROM drive_nodes WHERE id = ? \
         UNION SELECT n.parent FROM drive_nodes n JOIN up ON n.id = up.id) \
         SELECT EXISTS (SELECT 1 FROM up JOIN s3_buckets b ON b.node = up.id \
         JOIN drive_nodes f ON f.id = b.node WHERE f.trashed_at IS NULL)",
        [node],
        |r| r.get(0),
    )?)
}

/// Whether a folder holds any file, or folder an app created itself.
pub fn holds_keys(conn: &Connection, dir: &str) -> Result<bool> {
    // CROSS JOIN: from the folders down, never over the whole table.
    Ok(conn.query_row(
        "WITH RECURSIVE t(id) AS (SELECT ?1 UNION ALL SELECT n.id FROM t CROSS JOIN drive_nodes n \
         ON n.parent = t.id WHERE n.dir = 1 AND n.trashed_at IS NULL) \
         SELECT EXISTS (SELECT 1 FROM drive_nodes WHERE id = ?1 AND marker = 1) OR \
         EXISTS (SELECT 1 FROM t CROSS JOIN drive_nodes n ON n.parent = t.id \
         WHERE n.trashed_at IS NULL AND (n.dir = 0 OR n.marker = 1))",
        [dir],
        |r| r.get(0),
    )?)
}

#[derive(Clone, Debug)]
pub struct Bucket {
    pub name: String,
    /// Its folder in the Drive.
    pub node: String,
    /// Anyone can download, without a key (never list).
    pub public: bool,
    pub created_at: i64,
}

fn bucket(r: &Row) -> rusqlite::Result<Bucket> {
    Ok(Bucket {
        name: r.get(0)?,
        node: r.get(1)?,
        public: r.get(2)?,
        created_at: r.get(3)?,
    })
}

#[derive(Clone, Debug)]
pub struct AccessKey {
    pub id: String,
    /// Kept as it is: checking a signature takes the secret itself.
    pub secret: String,
    pub bucket: String,
    pub label: String,
    pub read_only: bool,
    pub created_at: i64,
    pub last_used: Option<i64>,
}

fn access_key(r: &Row) -> rusqlite::Result<AccessKey> {
    Ok(AccessKey {
        id: r.get(0)?,
        secret: r.get(1)?,
        bucket: r.get(2)?,
        label: r.get(3)?,
        read_only: r.get(4)?,
        created_at: r.get(5)?,
        last_used: r.get(6)?,
    })
}

const KEY_COLS: &str = "id, secret, bucket, label, read_only, created_at, last_used";

/// An upload in parts, not finished yet.
#[derive(Clone, Debug)]
pub struct Multi {
    pub id: String,
    pub bucket: String,
    pub key: String,
    pub content_type: String,
    pub meta: Option<String>,
    pub added_by: String,
    pub created_at: i64,
}

fn multi(r: &Row) -> rusqlite::Result<Multi> {
    Ok(Multi {
        id: r.get(0)?,
        bucket: r.get(1)?,
        key: r.get(2)?,
        content_type: r.get(3)?,
        meta: r.get(4)?,
        added_by: r.get(5)?,
        created_at: r.get(6)?,
    })
}

const MULTI_COLS: &str = "id, bucket, key, content_type, meta, added_by, created_at";

#[derive(Clone, Debug)]
pub struct Part {
    pub number: i32,
    /// Sealed, in `drive/parts/` here or `tmp/part-…` on the box.
    pub file: String,
    pub remote: bool,
    pub size: u64,
    pub sealed: u64,
    /// The MD5 of its bytes, in hex.
    pub etag: String,
    pub created_at: i64,
}

fn part(r: &Row) -> rusqlite::Result<Part> {
    Ok(Part {
        number: r.get(0)?,
        file: r.get(1)?,
        remote: r.get(2)?,
        size: r.get(3)?,
        sealed: r.get(4)?,
        etag: r.get(5)?,
        created_at: r.get(6)?,
    })
}

const PART_COLS: &str = "number, file, remote, size, sealed, etag, created_at";

struct Entry {
    id: String,
    name: String,
    dir: bool,
    marker: bool,
}

/// One line of a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A file (or a folder an app created: its key ends with `/`).
    Key {
        key: String,
        node: String,
    },
    Prefix(String),
}

impl Item {
    pub fn text(&self) -> &str {
        match self {
            Self::Key { key, .. } => key,
            Self::Prefix(p) => p,
        }
    }
}

struct Lister<'a> {
    db: &'a Db,
    prefix: &'a str,
    delimiter: Option<&'a str>,
    after: &'a str,
    max: usize,
    out: Vec<Item>,
    more: bool,
}

impl Lister<'_> {
    fn push(&mut self, item: Item) {
        if self.out.len() == self.max {
            self.more = true;
        } else {
            self.out.push(item);
        }
    }

    fn visit(&mut self, key: String, node: &str) {
        if key.as_str() <= self.after || !key.starts_with(self.prefix) {
            return;
        }
        let from = self.prefix.len();
        let group = self
            .delimiter
            .and_then(|d| key[from..].find(d).map(|i| &key[..from + i + d.len()]));
        match group {
            Some(g) => {
                let again = matches!(self.out.last(), Some(Item::Prefix(p)) if p == g);
                if g != self.after && !again {
                    self.push(Item::Prefix(g.to_string()));
                }
            }
            None => self.push(Item::Key {
                key,
                node: node.to_string(),
            }),
        }
    }

    /// Everything under the folder at `path` (`""` or ending with `/`).
    fn walk(&mut self, dir: &str, path: &str) -> Result<()> {
        let rest = self.prefix.get(path.len()..).unwrap_or("");
        for e in self.db.entries(dir, rest)? {
            if self.more {
                return Ok(());
            }
            if !e.dir {
                self.visit(format!("{path}{}", e.name), &e.id);
                continue;
            }
            let sub = format!("{path}{}/", e.name);
            let inside = self.after.starts_with(&sub);
            if sub.as_str() <= self.after && !inside {
                continue;
            }
            // Folders are the groups of the usual delimiter: no need to look
            // at all they hold, unless the listing resumes inside.
            if self.delimiter == Some("/") && (!inside || self.after == sub) {
                if !inside && holds_keys(&self.db.conn(), &e.id)? {
                    self.push(Item::Prefix(sub));
                }
                continue;
            }
            if e.marker {
                self.visit(sub.clone(), &e.id);
            }
            self.walk(&e.id, &sub)?;
        }
        Ok(())
    }
}

impl Db {
    // Buckets and their keys.

    pub fn add_bucket(&self, name: &str, node: &str, now: i64) -> Result<()> {
        self.conn().execute(
            "INSERT INTO s3_buckets (name, node, created_at) VALUES (?, ?, ?)",
            params![name, node, now],
        )?;
        Ok(())
    }

    pub fn bucket(&self, name: &str) -> Result<Option<Bucket>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT name, node, public, created_at FROM s3_buckets WHERE name = ?",
                [name],
                bucket,
            )
            .optional()?)
    }

    pub fn buckets(&self) -> Result<Vec<Bucket>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT name, node, public, created_at FROM s3_buckets ORDER BY name")?;
        Ok(stmt
            .query_map([], bucket)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_bucket_public(&self, name: &str, public: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE s3_buckets SET public = ? WHERE name = ?",
            params![public, name],
        )?;
        Ok(())
    }

    /// Forgets a bucket and its keys; its folder stays in the Drive.
    pub fn remove_bucket(&self, name: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM s3_keys WHERE bucket = ?", [name])?;
        tx.execute("DELETE FROM s3_buckets WHERE name = ?", [name])?;
        tx.commit()?;
        Ok(())
    }

    pub fn add_access_key(&self, k: &AccessKey) -> Result<()> {
        self.conn().execute(
            &format!("INSERT INTO s3_keys ({KEY_COLS}) VALUES (?, ?, ?, ?, ?, ?, ?)"),
            params![
                k.id,
                k.secret,
                k.bucket,
                k.label,
                k.read_only,
                k.created_at,
                k.last_used
            ],
        )?;
        Ok(())
    }

    pub fn access_key(&self, id: &str) -> Result<Option<AccessKey>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {KEY_COLS} FROM s3_keys WHERE id = ?"),
                [id],
                access_key,
            )
            .optional()?)
    }

    pub fn access_keys(&self) -> Result<Vec<AccessKey>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {KEY_COLS} FROM s3_keys ORDER BY created_at"
        ))?;
        Ok(stmt
            .query_map([], access_key)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn remove_access_key(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM s3_keys WHERE id = ?", [id])?;
        Ok(())
    }

    pub fn access_key_used(&self, id: &str, now: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE s3_keys SET last_used = ? WHERE id = ?",
            params![now, id],
        )?;
        Ok(())
    }

    // Folders apps create themselves, and folders deletions leave empty.

    pub fn set_marker(&self, dir: &str, marker: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE drive_nodes SET marker = ? WHERE id = ? AND dir = 1",
            params![marker, dir],
        )?;
        Ok(())
    }

    pub fn is_marker(&self, dir: &str) -> Result<bool> {
        Ok(self
            .conn()
            .query_row("SELECT marker FROM drive_nodes WHERE id = ?", [dir], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(false))
    }

    /// Removes the folders in buckets that hold nothing, not even in the
    /// trash, since `before`: S3 has no folders, so apps never remove them.
    pub fn prune_bucket_folders(&self, before: i64) -> Result<usize> {
        let mut total = 0;
        loop {
            // The folders above may be empty now: again until none is.
            let n = self.conn().execute(
                &format!(
                    "{IN_BUCKETS} DELETE FROM drive_nodes WHERE id IN app AND dir = 1 AND marker = 0 \
                     AND trashed_at IS NULL AND limit_bytes IS NULL AND modified_at < ? \
                     AND NOT EXISTS (SELECT 1 FROM drive_nodes c WHERE c.parent = drive_nodes.id) \
                     AND NOT EXISTS (SELECT 1 FROM drive_links l WHERE l.node = drive_nodes.id)"
                ),
                [before],
            )?;
            if n == 0 {
                return Ok(total);
            }
            total += n;
        }
    }

    /// Takes back what apps deleted from a bucket since then, unless
    /// something has the same name again. Returns how many came back and how
    /// many did not.
    pub fn restore_app_deletes(&self, bucket: &str, since: i64) -> Result<(usize, usize)> {
        // Newest first: of several deleted under one name, the last wins.
        let found: Vec<(String, String, String)> = {
            let conn = self.conn();
            let mut stmt = conn.prepare(
                "WITH RECURSIVE t(id) AS (SELECT ?1 UNION ALL SELECT n.id FROM t CROSS JOIN drive_nodes n \
                 ON n.parent = t.id WHERE n.dir = 1 AND n.trashed_at IS NULL) \
                 SELECT n.id, n.parent, n.name FROM t CROSS JOIN drive_nodes n ON n.parent = t.id \
                 WHERE n.trash_root = 1 AND n.dir = 0 AND n.trashed_at >= ?2 AND n.trashed_by LIKE 'app:%' \
                 ORDER BY n.trashed_at DESC, n.modified_at DESC",
            )?;
            stmt.query_map(params![bucket, since], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let (mut back, mut left) = (0, 0);
        for (id, parent, name) in found {
            if self.child(&parent, &name)?.is_some() {
                left += 1;
            } else {
                self.restore(&id)?;
                back += 1;
            }
        }
        Ok((back, left))
    }

    // Listing.

    /// What a folder holds whose name starts with `start`, in the order of
    /// the keys they make: a folder's name counts with its `/`.
    fn entries(&self, dir: &str, start: &str) -> Result<Vec<Entry>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT id, name, dir, marker FROM drive_nodes \
             WHERE parent = ?1 AND trashed_at IS NULL AND name >= ?2 AND name < ?3",
        )?;
        let mut out: Vec<Entry> = stmt
            .query_map(params![dir, start, format!("{start}\u{10FFFF}")], |r| {
                Ok(Entry {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    dir: r.get(2)?,
                    marker: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        fn bytes(e: &Entry) -> impl Iterator<Item = u8> + '_ {
            e.name.bytes().chain(e.dir.then_some(b'/'))
        }
        out.sort_unstable_by(|a, b| bytes(a).cmp(bytes(b)));
        Ok(out)
    }

    /// The keys of a bucket (whose folder is `root`) starting with `prefix`,
    /// after `after`, grouped at `delimiter`; and whether there are more.
    pub fn list_keys(
        &self,
        root: &str,
        prefix: &str,
        delimiter: Option<&str>,
        after: &str,
        max: usize,
    ) -> Result<(Vec<Item>, bool)> {
        let mut l = Lister {
            db: self,
            prefix,
            delimiter: delimiter.filter(|d| !d.is_empty()),
            after,
            max,
            out: Vec::new(),
            more: false,
        };
        if max == 0 {
            return Ok((l.out, false));
        }
        let mut dir = root.to_string();
        let path = &prefix[..prefix.rfind('/').map_or(0, |i| i + 1)];
        for name in path.split_terminator('/') {
            match self.child(&dir, name)? {
                Some(n) if n.dir => dir = n.id,
                _ => return Ok((l.out, false)),
            }
        }
        if !path.is_empty() && path == prefix && self.is_marker(&dir)? {
            l.visit(path.to_string(), &dir);
        }
        l.walk(&dir, path)?;
        Ok((l.out, l.more))
    }

    // Uploads in parts.

    pub fn add_multi(&self, m: &Multi) -> Result<()> {
        self.conn().execute(
            &format!("INSERT INTO s3_multis ({MULTI_COLS}) VALUES (?, ?, ?, ?, ?, ?, ?)"),
            params![
                m.id,
                m.bucket,
                m.key,
                m.content_type,
                m.meta,
                m.added_by,
                m.created_at
            ],
        )?;
        Ok(())
    }

    pub fn multi(&self, id: &str) -> Result<Option<Multi>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {MULTI_COLS} FROM s3_multis WHERE id = ?"),
                [id],
                multi,
            )
            .optional()?)
    }

    pub fn multis(&self, bucket: &str) -> Result<Vec<Multi>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {MULTI_COLS} FROM s3_multis WHERE bucket = ? ORDER BY key, id"
        ))?;
        Ok(stmt
            .query_map([bucket], multi)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Uploads nothing was added to since `before`.
    pub fn stale_multis(&self, before: i64) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM s3_multis m WHERE created_at < ?1 AND NOT EXISTS \
             (SELECT 1 FROM s3_parts p WHERE p.multi = m.id AND p.created_at >= ?1)",
        )?;
        Ok(stmt
            .query_map([before], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn parts(&self, multi: &str) -> Result<Vec<Part>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {PART_COLS} FROM s3_parts WHERE multi = ? ORDER BY number"
        ))?;
        Ok(stmt
            .query_map([multi], part)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Records a part; returns the one it replaces. `None` if the upload is
    /// gone meanwhile.
    pub fn add_part(&self, multi: &str, p: &Part) -> Result<Option<Option<Part>>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let there: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM s3_multis WHERE id = ?)",
            [multi],
            |r| r.get(0),
        )?;
        if !there {
            return Ok(None);
        }
        let old = tx
            .query_row(
                &format!("SELECT {PART_COLS} FROM s3_parts WHERE multi = ? AND number = ?"),
                params![multi, p.number],
                part,
            )
            .optional()?;
        tx.execute(
            &format!(
                "INSERT OR REPLACE INTO s3_parts (multi, {PART_COLS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
            ),
            params![
                multi,
                p.number,
                p.file,
                p.remote,
                p.size,
                p.sealed,
                p.etag,
                p.created_at
            ],
        )?;
        tx.commit()?;
        Ok(Some(old))
    }

    pub fn part_exists(&self, file: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM s3_parts WHERE file = ?)",
            [file],
            |r| r.get(0),
        )?)
    }

    /// Bytes the parts take, all together and on this server.
    pub fn parts_bytes(&self) -> Result<(u64, u64)> {
        Ok(self.conn().query_row(
            "SELECT COALESCE(SUM(sealed), 0), COALESCE(SUM(IIF(remote, 0, sealed)), 0) FROM s3_parts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Forgets an upload; returns its parts, whose files are to be deleted.
    pub fn remove_multi(&self, id: &str) -> Result<Vec<Part>> {
        let parts = self.parts(id)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM s3_parts WHERE multi = ?", [id])?;
        tx.execute("DELETE FROM s3_multis WHERE id = ?", [id])?;
        tx.commit()?;
        Ok(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive_db::{
        Expect, ROOT, Refused, S3Put,
        tests::{db, file},
    };

    fn put(db: &Db, root: &str, key: &str) -> Result<crate::drive_db::Node> {
        put_if(db, root, key, Expect::Anything)
    }

    fn put_if(db: &Db, root: &str, key: &str, expect: Expect) -> Result<crate::drive_db::Node> {
        let mut parts: Vec<&str> = key.split('/').collect();
        let name = parts.pop().unwrap();
        let parent = db.ensure_dirs(root, &parts, 1)?;
        let object = crate::token(8);
        let s3 = S3Put {
            etag: format!("tag-{key}"),
            meta: None,
            expect,
        };
        let mut f = file(&parent, name, &object, true);
        f.s3 = Some(&s3);
        f.added_by = "app:t";
        db.add_file(&f)
    }

    fn bucket() -> (Db, String) {
        let db = db();
        let b = db.create_dir(ROOT, "b", 1).unwrap();
        db.add_bucket("bucket", &b.id, 1).unwrap();
        (db, b.id)
    }

    /// Every page of a listing, `max` at a time.
    fn list(db: &Db, root: &str, prefix: &str, d: Option<&str>, max: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        loop {
            let after = out.last().cloned().unwrap_or_default();
            let (items, more) = db.list_keys(root, prefix, d, &after, max).unwrap();
            out.extend(items.iter().map(|i| i.text().to_string()));
            if !more {
                return out;
            }
            assert_eq!(items.len(), max);
        }
    }

    #[test]
    fn lists_like_s3() {
        let (db, b) = bucket();
        // `-` and `.` sort before `/`, `0` after: folders go by `name/`.
        let keys = [
            "a-b", "a.txt", "a/1", "a/b/c", "a/b/d", "a/b0", "a0", "é/x", "z",
        ];
        for k in keys.iter().rev() {
            put(&db, &b, k).unwrap();
        }
        // Left empty: S3 has no such thing.
        db.ensure_dirs(&b, &["empty", "deep"], 1).unwrap();
        let mut sorted = keys.to_vec();
        sorted.sort();
        for max in [1, 2, 3, 1000] {
            assert_eq!(list(&db, &b, "", None, max), sorted, "{max}");
            assert_eq!(
                list(&db, &b, "", Some("/"), max),
                ["a-b", "a.txt", "a/", "a0", "z", "é/"],
                "{max}"
            );
            assert_eq!(list(&db, &b, "a/", Some("/"), max), ["a/1", "a/b/", "a/b0"]);
            assert_eq!(list(&db, &b, "a/b", None, max), ["a/b/c", "a/b/d", "a/b0"]);
            assert_eq!(list(&db, &b, "a/b", Some("/"), max), ["a/b/", "a/b0"]);
            assert_eq!(list(&db, &b, "a", Some("b"), max), {
                let mut v = vec!["a-b", "a.txt", "a/1", "a/b", "a0"];
                v.sort();
                v
            });
            assert!(list(&db, &b, "nope/", None, max).is_empty());
        }
        // From the middle of a group: it still shows what is left of it.
        let (items, _) = db.list_keys(&b, "", Some("/"), "a/b/c", 10).unwrap();
        assert_eq!(items[0], Item::Prefix("a/".into()));
    }

    #[test]
    fn folders_apps_make() {
        let (db, b) = bucket();
        let d = db.ensure_dirs(&b, &["d"], 1).unwrap();
        assert!(list(&db, &b, "", None, 10).is_empty());
        db.set_marker(&d, true).unwrap();
        put(&db, &b, "d/x").unwrap();
        assert_eq!(list(&db, &b, "", None, 1), ["d/", "d/x"]);
        assert_eq!(list(&db, &b, "d/", Some("/"), 1), ["d/", "d/x"]);
        assert_eq!(list(&db, &b, "", Some("/"), 1), ["d/"]);
        db.ensure_dirs(&b, &["e", "f"], 1).unwrap();
        assert_eq!(db.prune_bucket_folders(1000).unwrap(), 2);
        assert!(db.child(&b, "d").unwrap().is_some());
        assert!(db.child(&b, "e").unwrap().is_none());
    }

    #[test]
    fn takes_its_name_or_nothing() {
        let (db, b) = bucket();
        let refused = |r: Result<crate::drive_db::Node>| {
            r.unwrap_err().downcast::<Refused>().expect("refused")
        };
        let x = put(&db, &b, "x").unwrap();
        assert_eq!(
            refused(put_if(&db, &b, "x", Expect::Nothing)),
            Refused::Condition
        );
        assert_eq!(
            refused(put_if(&db, &b, "x", Expect::Etag("other".into()))),
            Refused::Condition
        );
        assert_eq!(
            put_if(&db, &b, "x", Expect::Etag("tag-x".into()))
                .unwrap()
                .id,
            x.id
        );
        let y = put(&db, &b, "d/y").unwrap();
        assert_eq!(refused(put(&db, &b, "d")), Refused::Folder);
        // Once empty, the folder makes way.
        db.trash(&y.id, "app:t", 5).unwrap();
        assert_eq!(put(&db, &b, "d").unwrap().name, "d");
    }

    #[test]
    fn apps_deletions_last_a_week_and_leave_no_object() {
        const DAY: i64 = 86400;
        let (db, b) = bucket();
        let now = 100 * DAY;
        let theirs = put(&db, &b, "dir/x").unwrap();
        let replaced = put(&db, &b, "y").unwrap();
        put(&db, &b, "y").unwrap();
        let mine = db.add_file(&file(ROOT, "mine", "mine", false)).unwrap();
        let objects: Vec<String> = [&theirs, &replaced, &mine]
            .iter()
            .flat_map(|n| db.versions(&n.id).unwrap())
            .map(|v| v.object)
            .collect();
        assert_eq!(objects.len(), 4);
        db.add_manifest("m", now - 9 * DAY, 1, &objects).unwrap();
        db.trash(&theirs.id, "app:t", now - 8 * DAY).unwrap();
        db.trash(&mine.id, "admin", now - 8 * DAY).unwrap();
        assert_eq!(db.trash_items(true).unwrap().len(), 1);
        // The replaced version of y dates from 1000, long ago.
        assert_eq!(
            db.expire_trash_and_versions(now - 30 * DAY, now - 7 * DAY)
                .unwrap(),
            2
        );
        let unused = db.unused_objects().unwrap();
        assert_eq!(unused.len(), 2);
        // Neither waits for the manifest listing it.
        assert!(unused.iter().all(|(_, span)| span.is_none()));
        // Mine stays, then waits for the manifest.
        assert!(db.node(&mine.id).unwrap().is_some());
        db.expire_trash_and_versions(now, now).unwrap();
        let unused = db.unused_objects().unwrap();
        assert!(
            unused
                .iter()
                .any(|(o, span)| o.hash == "mine" && span.is_some())
        );
    }

    #[test]
    fn takes_deletions_back() {
        let (db, b) = bucket();
        for (key, at) in [("a/x", 10), ("a/x", 20), ("a/y", 30), ("z", 5)] {
            let n = put(&db, &b, key).unwrap();
            db.trash(&n.id, "app:t", at).unwrap();
        }
        put(&db, &b, "a/y").unwrap();
        // The older x and the y that is there again stay in the trash.
        assert_eq!(db.restore_app_deletes(&b, 10).unwrap(), (1, 2));
        assert_eq!(list(&db, &b, "", None, 10), ["a/x", "a/y"]);
    }
}
