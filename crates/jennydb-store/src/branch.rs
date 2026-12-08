//! Branches and commits (SPEC 6.2).
//!
//! A commit and all of its query rows are written in one transaction, as the
//! permission hardening requires (SPEC appendix A.2): the database refuses commit rows
//! from any other transaction.
//!
//! SPEC-GAP: the spec describes optimistic concurrency: build the commit on the head
//! that was read, compare-and-swap the branch, retry up to five times. This
//! implementation locks the branch row first (`SELECT .. FOR UPDATE`) and builds the
//! commit on the head it finds. The result is the same chain of commits, without the
//! spurious `REF_CONFLICT` that five attempts give when many writers share a branch.
//! A real conflict is still reported: a caller that changes named paths can pass the
//! head its decision was based on (`expected_head`), and if someone changed one of the
//! same paths since then, the commit fails with `REF_CONFLICT`.

use std::time::{SystemTime, UNIX_EPOCH};

use jennydb_core::commit::MAX_CHANGES;
use jennydb_core::compress::{compress, load_object};
use jennydb_core::text;
use jennydb_core::{Commit, Error, ErrorCode, ObjectId, ObjectType};

use crate::error::{from_pg, internal, permission_denied};
use crate::{Result, Store};

pub const MAX_REF_NAME_BYTES: usize = 255;
pub const DEFAULT_PAGE: usize = 50;
pub const MAX_PAGE: usize = 500;

/// Who is writing: recorded in the commit and in the attestation of every added Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub agent: String,
    pub model: Option<String>,
    pub session: Option<String>,
}

/// A branch or tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefInfo {
    pub name: String,
    pub commit_id: ObjectId,
    /// `branch` or `tag`.
    pub kind: String,
    pub protected: bool,
    /// The database role that owns the ref.
    pub owner: String,
    /// Unix milliseconds; `None` means the ref does not expire.
    pub expires_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

/// A commit, as recorded in its object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub id: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: String,
    pub message: Option<String>,
    pub generation: u64,
    /// Unix milliseconds, as stated by the writer.
    pub created_at_ms: u64,
}

impl CommitInfo {
    fn from_commit(id: ObjectId, c: Commit) -> Self {
        CommitInfo {
            id,
            parents: c.parents,
            author: c.author,
            message: c.message,
            generation: c.generation,
            created_at_ms: c.created_at,
        }
    }
}

/// One page of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// Pass this as `cursor` to get the next page. `None` on the last page.
    pub next_cursor: Option<String>,
}

/// What to commit.
#[derive(Debug, Clone, Default)]
pub struct CommitRequest<'a> {
    pub branch: &'a str,
    /// Nodes to add. They must have been written (`Store::write_nodes`).
    pub adds: &'a [ObjectId],
    /// Nodes to withdraw.
    pub retracts: &'a [ObjectId],
    /// Named-entry changes; `None` deletes the path.
    pub paths: &'a [(String, Option<ObjectId>)],
    pub message: Option<&'a str>,
    /// A retry with the same key (and author) returns the first commit.
    pub idempotency_key: Option<&'a str>,
    /// The branch head that the path changes were decided on. If the branch has moved
    /// since and one of these paths was changed, the commit fails with `REF_CONFLICT`.
    pub expected_head: Option<ObjectId>,
}

fn ref_not_found(name: &str) -> Error {
    Error::new(
        ErrorCode::RefNotFound,
        format!("There is no branch or tag '{name}'."),
        "Create it with jennydb_branch, or list branches with jennydb_status.",
    )
}

fn ref_protected(name: &str) -> Error {
    Error::new(
        ErrorCode::RefProtected,
        format!("Branch '{name}' is protected."),
        "Write to your own branch (jennydb_branch), then submit it with jennydb_merge.",
    )
}

fn ref_exists(name: &str, owner: &str) -> Error {
    Error::new(
        ErrorCode::RefExists,
        format!("A branch named '{name}' already exists and belongs to '{owner}'."),
        "Pick another name, or omit name to get your default branch.",
    )
}

fn ref_conflict(path: &str, branch: &str) -> Error {
    Error::new(
        ErrorCode::RefConflict,
        format!("Path '{path}' was changed on '{branch}' since you read it."),
        format!(
            "Path {path} changed on {branch}. Read it again with jennydb_read, then retry your write."
        ),
    )
}

fn node_not_found(id: &ObjectId) -> Error {
    Error::new(
        ErrorCode::NodeNotFound,
        format!("There is no node {id}."),
        "Check the id with jennydb_query.",
    )
}

fn commit_not_found(id: &str) -> Error {
    Error::new(
        ErrorCode::CommitNotFound,
        format!("There is no commit {id}."),
        "Check the id with jennydb_log.",
    )
}

/// Checks a ref name against the rule the schema enforces:
/// `^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$`, at most 255 bytes.
pub fn check_ref_name(name: &str) -> Result<()> {
    let segment_ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    // A name that looks like an object id (8 or more hex digits) would shadow the commit
    // it spells wherever a ref name or an id is accepted.
    let like_an_id = (8..=64).contains(&name.len())
        && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if like_an_id {
        return Err(Error::invalid_argument(
            "name",
            "must not consist only of hexadecimal digits, which would read as an object id",
        ));
    }
    if name.is_empty() || name.len() > MAX_REF_NAME_BYTES || !name.split('/').all(segment_ok) {
        return Err(Error::invalid_argument(
            "name",
            "must be 1-255 characters from [A-Za-z0-9._-], in segments separated by '/'",
        ));
    }
    Ok(())
}

const REF_COLUMNS: &str = "name, commit_id::bytea, kind, protected, owner, \
     (extract(epoch FROM expires_at) * 1000)::bigint, (extract(epoch FROM updated_at) * 1000)::bigint";

fn ref_from(row: &tokio_postgres::Row) -> Result<RefInfo> {
    Ok(RefInfo {
        name: row.get(0),
        commit_id: ObjectId::from_slice(row.get::<_, &[u8]>(1))
            .ok_or_else(|| internal("a ref points at an id that is not 32 bytes"))?,
        kind: row.get(2),
        protected: row.get(3),
        owner: row.get(4),
        expires_at_ms: row.get(5),
        updated_at_ms: row.get(6),
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn bytes_of(ids: &[ObjectId]) -> Vec<&[u8]> {
    ids.iter().map(|id| id.as_bytes().as_slice()).collect()
}

impl Store {
    /// Looks up a branch or tag. `REF_NOT_FOUND` if there is none.
    pub async fn get_ref(&self, name: &str) -> Result<RefInfo> {
        let client = self.client().await?;
        let sql = format!("SELECT {REF_COLUMNS} FROM jennydb.refs WHERE name = $1");
        match client
            .query_opt(&sql, &[&name])
            .await
            .map_err(|e| from_pg(&e))?
        {
            Some(row) => ref_from(&row),
            None => Err(ref_not_found(name)),
        }
    }

    /// Lists refs by name. `prefix` is matched literally.
    pub async fn list_refs(
        &self,
        prefix: Option<&str>,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<Page<RefInfo>> {
        let limit = limit.clamp(1, MAX_PAGE);
        let client = self.client().await?;
        // starts_with, not LIKE: '%' and '_' in a prefix must not act as wildcards.
        let sql = format!(
            "SELECT {REF_COLUMNS} FROM jennydb.refs \
             WHERE starts_with(name, $1) AND name > $2 ORDER BY name LIMIT $3"
        );
        let rows = client
            .query(
                &sql,
                &[
                    &prefix.unwrap_or(""),
                    &cursor.unwrap_or(""),
                    &(limit as i64 + 1),
                ],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        let mut items = rows.iter().map(ref_from).collect::<Result<Vec<_>>>()?;
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|r| r.name.clone())
        } else {
            None
        };
        Ok(Page { items, next_cursor })
    }

    /// Creates a branch at `from`: the head of a branch or tag, or a commit id. If a branch of that name already exists
    /// and belongs to the caller it is returned as it is (`created` is false); if it
    /// belongs to someone else the result is `REF_EXISTS`.
    pub async fn create_branch(
        &self,
        name: &str,
        from: &str,
        ttl_days: Option<u32>,
    ) -> Result<(RefInfo, bool)> {
        check_ref_name(name)?;
        // `from` is a branch or tag name, or a commit id: any commit can be branched from.
        let base = self.resolve_commit(from).await?;
        // A connection is never held across a call that takes another one: with a full
        // pool, every task would wait for a second connection and none would finish.
        let sql = format!(
            "INSERT INTO jennydb.refs (name, commit_id, expires_at) \
             VALUES ($1, $2::bytea, now() + make_interval(days => $3)) \
             ON CONFLICT (name) DO NOTHING RETURNING {REF_COLUMNS}"
        );
        let ttl: Option<i32> = ttl_days.map(|d| d.min(36_500) as i32);
        let created = {
            let client = self.client().await?;
            client
                .query_opt(&sql, &[&name, &base.as_bytes().as_slice(), &ttl])
                .await
                .map_err(|e| from_pg(&e))?
        };
        if let Some(row) = created {
            return Ok((ref_from(&row)?, true));
        }
        let existing = self.get_ref(name).await?;
        let mine: bool = {
            let client = self.client().await?;
            client
                .query_one("SELECT $1 = jennydb.caller()", &[&existing.owner])
                .await
                .map_err(|e| from_pg(&e))?
                .get(0)
        };
        if mine && existing.kind == "branch" {
            Ok((existing, false))
        } else {
            Err(ref_exists(name, &existing.owner))
        }
    }

    /// Deletes a branch. Agents can delete only their own, unprotected branches.
    pub async fn delete_branch(&self, name: &str) -> Result<()> {
        // Checked first so that the owner of the tables, who bypasses row-level
        // security, cannot delete a protected branch by accident either.
        let existing = self.get_ref(name).await?;
        if existing.protected {
            return Err(ref_protected(name));
        }
        // Through a function, not DELETE: agents have no table-level DELETE (it would
        // also let them lock the table). The function deletes an unprotected, unheld ref
        // for its owner, or for a role with the admin's DELETE right.
        let deleted: bool = {
            let client = self.client().await?;
            client
                .query_one("SELECT jennydb.delete_ref($1)", &[&name])
                .await
                .map_err(|e| from_pg(&e))?
                .get(0)
        };
        if deleted {
            return Ok(());
        }
        // Not deleted: it is someone else's, or held.
        match self.get_ref(name).await {
            Err(e) => Err(e),
            Ok(r) if r.protected => Err(ref_protected(name)),
            Ok(r) => Err(permission_denied(format_args!(
                "branch '{name}' belongs to '{}'",
                r.owner
            ))),
        }
    }

    /// Fails early, before any data is uploaded, when a commit to `name` cannot succeed
    /// because the branch does not exist, is protected, or is a tag. (Whether the caller
    /// owns the branch is decided by the commit itself.)
    pub async fn check_committable(&self, name: &str) -> Result<()> {
        let existing = self.get_ref(name).await?;
        if existing.protected {
            return Err(ref_protected(name));
        }
        if existing.kind != "branch" {
            return Err(Error::invalid_argument(
                "branch",
                "is a tag; tags cannot be committed to",
            ));
        }
        Ok(())
    }

    /// Marks a branch as protected: from then on it changes only by merge. For admins
    /// and the owner of the installation.
    pub async fn protect_branch(&self, name: &str) -> Result<RefInfo> {
        let updated = {
            let client = self.client().await?;
            client
                .execute(
                    "UPDATE jennydb.refs SET protected = true WHERE name = $1 AND kind = 'branch'",
                    &[&name],
                )
                .await
                .map_err(|e| from_pg(&e))?
        };
        let existing = self.get_ref(name).await?;
        if updated == 1 || existing.protected {
            Ok(existing)
        } else {
            Err(permission_denied(format_args!(
                "only an admin can protect branch '{name}'"
            )))
        }
    }

    /// The name this connection's writes are attributed to (see `jennydb.caller()`), or
    /// the login role on a database that is not initialized yet.
    pub async fn whoami(&self) -> Result<String> {
        let client = self.client().await?;
        let row = client
            .query_one(
                "SELECT CASE WHEN current_setting('role') IN ('none', 'jennydb_reader', 'jennydb_agent', \
                        'jennydb_merger', 'jennydb_admin') THEN session_user::text ELSE current_setting('role') END",
                &[],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        Ok(row.get(0))
    }

    /// Reads and verifies a commit object. `COMMIT_NOT_FOUND` if there is none.
    pub async fn get_commit(&self, id: &ObjectId) -> Result<CommitInfo> {
        Ok(CommitInfo::from_commit(*id, self.load_commit(id).await?))
    }

    async fn load_commit(&self, id: &ObjectId) -> Result<Commit> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT kind, codec, raw_size, data FROM jennydb.objects WHERE id = $1::bytea",
                &[&id.as_bytes().as_slice()],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        let Some(row) = row else {
            return Err(commit_not_found(&id.to_hex()));
        };
        let (kind, codec, raw_size): (i16, i16, i32) = (row.get(0), row.get(1), row.get(2));
        if kind != ObjectType::Commit.tag() as i16 {
            return Err(commit_not_found(&id.to_hex()));
        }
        let body = load_object(
            id,
            ObjectType::Commit,
            codec,
            raw_size.max(0) as usize,
            row.get(3),
        )?;
        Commit::decode(&body)
    }

    async fn commit_by_key(&self, author: &str, key: &str) -> Result<Option<(ObjectId, Commit)>> {
        let row = self
            .client()
            .await?
            .query_opt(
                // db_user too: a key belongs to the database role that used it, so nobody
                // else's commit can be returned as the answer to this caller's retry.
                "SELECT id::bytea FROM jennydb.commits \
                 WHERE db_user = jennydb.caller() AND author = $1 AND idempotency_key = $2",
                &[&author, &key],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        match row.and_then(|r| ObjectId::from_slice(r.get::<_, &[u8]>(0))) {
            Some(id) => Ok(Some((id, self.load_commit(&id).await?))),
            None => Ok(None),
        }
    }

    /// The answer to a commit whose idempotency key was used before: the earlier commit,
    /// if this is the same request again. A key that comes back with other content, or
    /// for another branch, is a mistake by the caller, and answering it with the earlier
    /// commit would report work as saved that was not.
    async fn answer_retry(
        &self,
        c: &OneCommit<'_>,
        author: &str,
        id: ObjectId,
        done: Commit,
    ) -> Result<CommitInfo> {
        let different = || {
            Error::invalid_argument(
                "idempotency_key",
                "was already used for a different commit; use a new key for new work",
            )
        };
        // The request in the form the stored commit has; its parent, time and
        // generation are not part of the comparison.
        let asked = Commit {
            parents: vec![id],
            adds: c.adds.to_vec(),
            retracts: c.retracts.to_vec(),
            paths: c.paths.to_vec(),
            author: author.to_owned(),
            message: c.message.map(str::to_owned),
            created_at: 0,
            generation: 1,
            idempotency_key: c.idempotency_key.map(str::to_owned),
        }
        .canonical()?;
        if asked.adds != done.adds
            || asked.retracts != done.retracts
            || asked.paths != done.paths
            || asked.message != done.message
        {
            return Err(different());
        }
        // ...and it was made on this branch.
        let head = self.get_ref(c.branch).await?.commit_id;
        let on_branch: bool = {
            let client = self.client().await?;
            client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM jennydb.ancestors($1::bytea) a WHERE a.id = $2::bytea)",
                    &[&head.as_bytes().as_slice(), &id.as_bytes().as_slice()],
                )
                .await
                .map_err(|e| from_pg(&e))?
                .get(0)
        };
        if !on_branch {
            return Err(different());
        }
        Ok(CommitInfo::from_commit(id, done))
    }

    /// Commits to a branch (SPEC 6.2). Returns the new head.
    ///
    /// - A commit with more than 100,000 adds plus retracts is written as a chain of
    ///   commits; the last one carries the paths and the idempotency key.
    /// - Protected branches are refused with `REF_PROTECTED`: they change only by merge.
    pub async fn commit(&self, who: &Identity, request: &CommitRequest<'_>) -> Result<CommitInfo> {
        self.commit_with_limit(who, request, MAX_CHANGES).await
    }

    /// [`Store::commit`] with a configurable split size, so tests can exercise
    /// splitting without writing 100,000 nodes.
    #[doc(hidden)]
    pub async fn commit_with_limit(
        &self,
        who: &Identity,
        request: &CommitRequest<'_>,
        max_changes: usize,
    ) -> Result<CommitInfo> {
        check_ref_name(request.branch)?;
        // Canonical forms, so that the idempotency lookup uses what will be stored.
        let author = text::canonical_text("agent", &who.agent, 1, text::MAX_AUTHOR_CHARS)?;
        let key = match request.idempotency_key {
            Some(k) => Some(text::canonical_text(
                "idempotency_key",
                k,
                1,
                text::MAX_IDEMPOTENCY_KEY_CHARS,
            )?),
            None => None,
        };
        let dedup = |ids: &[ObjectId]| {
            let mut v = ids.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        };
        let (adds, retracts) = (dedup(request.adds), dedup(request.retracts));

        // Split oversized changes: adds first, then retracts.
        let max_changes = max_changes.max(1);
        let mut parts: Vec<(&[ObjectId], &[ObjectId])> = Vec::new();
        let (mut a, mut r) = (&adds[..], &retracts[..]);
        loop {
            let take_a = a.len().min(max_changes);
            let take_r = r.len().min(max_changes - take_a);
            parts.push((&a[..take_a], &r[..take_r]));
            (a, r) = (&a[take_a..], &r[take_r..]);
            if a.is_empty() && r.is_empty() {
                break;
            }
        }

        let last = parts.len() - 1;
        if let Some(key) = &key
            && let Some((id, done)) = self.commit_by_key(&author, key).await?
        {
            // The key is carried by the last part.
            let (part_adds, part_retracts) = parts[last];
            let asked = OneCommit {
                branch: request.branch,
                adds: part_adds,
                retracts: part_retracts,
                paths: request.paths,
                message: request.message,
                idempotency_key: Some(key),
                expected_head: None,
            };
            return self.answer_retry(&asked, &author, id, done).await;
        }
        let mut head = None;
        for (i, (part_adds, part_retracts)) in parts.into_iter().enumerate() {
            let is_last = i == last;
            let one = OneCommit {
                branch: request.branch,
                adds: part_adds,
                retracts: part_retracts,
                paths: if is_last { request.paths } else { &[] },
                message: request.message,
                idempotency_key: if is_last { key.as_deref() } else { None },
                // Only the first part can conflict with what the caller read.
                expected_head: if i == 0 { request.expected_head } else { None },
            };
            head = Some(self.commit_one(who, &author, &one).await?);
        }
        head.ok_or_else(|| internal("a commit was split into zero parts"))
    }

    async fn commit_one(
        &self,
        who: &Identity,
        author: &str,
        c: &OneCommit<'_>,
    ) -> Result<CommitInfo> {
        let pg = |e: tokio_postgres::Error| from_pg(&e);
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg)?;
        // Before checking that the Nodes exist: keep the garbage collector out. A reader
        // role fails here, with the permission error it should get.
        tx.batch_execute(crate::gc::WRITER_GUARD)
            .await
            .map_err(pg)?;

        // Lock the branch. Row-level security hides rows the caller may not update.
        let locked = tx
            .query_opt(
                "SELECT commit_id::bytea, protected, kind FROM jennydb.refs WHERE name = $1 FOR UPDATE",
                &[&c.branch],
            )
            .await;
        let locked = match locked {
            Ok(row) => row,
            // No UPDATE right on refs at all (a reader).
            Err(e) => return Err(from_pg(&e)),
        };
        let Some(row) = locked else {
            // Give the connection back before looking the branch up on another one.
            drop(tx);
            drop(client);
            return match self.get_ref(c.branch).await {
                Err(e) => Err(e),
                Ok(r) if r.protected => Err(ref_protected(c.branch)),
                Ok(r) => Err(permission_denied(format_args!(
                    "branch '{}' belongs to '{}'",
                    c.branch, r.owner
                ))),
            };
        };
        if row.get::<_, bool>(1) {
            return Err(ref_protected(c.branch));
        }
        if row.get::<_, &str>(2) != "branch" {
            return Err(Error::invalid_argument(
                "branch",
                "is a tag; tags cannot be committed to",
            ));
        }
        let head = ObjectId::from_slice(row.get::<_, &[u8]>(0))
            .ok_or_else(|| internal("a ref points at an id that is not 32 bytes"))?;
        let head_bytes = head.as_bytes().as_slice();
        let generation: i64 = tx
            .query_one(
                "SELECT generation FROM jennydb.commits WHERE id = $1::bytea",
                &[&head_bytes],
            )
            .await
            .map_err(pg)?
            .get(0);

        // Did someone change one of our paths since the caller looked?
        if let Some(base) = c.expected_head
            && base != head
            && !c.paths.is_empty()
        {
            let paths: Vec<&str> = c.paths.iter().map(|p| p.0.as_str()).collect();
            // Commits reachable from the head without passing through the base.
            let changed = tx
                .query_opt(
                    "WITH RECURSIVE since(id) AS ( \
                       SELECT $1::bytea \
                       UNION \
                       SELECT p.parent_id::bytea FROM jennydb.commit_parents p \
                       JOIN since ON p.commit_id = since.id WHERE p.parent_id <> $2::bytea) \
                     SELECT cp.path FROM jennydb.commit_paths cp JOIN since ON cp.commit_id = since.id \
                     WHERE cp.path = ANY($3::text[]) ORDER BY cp.path LIMIT 1",
                    &[&head_bytes, &base.as_bytes().as_slice(), &paths],
                )
                .await
                .map_err(pg)?;
            if let Some(row) = changed {
                return Err(ref_conflict(row.get(0), c.branch));
            }
        }

        // Everything the commit mentions must be a Node that exists.
        let mut mentioned: Vec<ObjectId> = c.adds.iter().chain(c.retracts).copied().collect();
        mentioned.extend(c.paths.iter().filter_map(|p| p.1));
        mentioned.sort_unstable();
        mentioned.dedup();
        let unknown = tx
            .query_opt(
                "SELECT t.id FROM unnest($1::bytea[]) AS t(id) \
                 WHERE NOT EXISTS (SELECT 1 FROM jennydb.nodes n WHERE n.id = t.id) LIMIT 1",
                &[&bytes_of(&mentioned)],
            )
            .await
            .map_err(pg)?;
        if let Some(row) = unknown
            && let Some(id) = ObjectId::from_slice(row.get::<_, &[u8]>(0))
        {
            return Err(node_not_found(&id));
        }

        let commit = Commit {
            parents: vec![head],
            adds: c.adds.to_vec(),
            retracts: c.retracts.to_vec(),
            paths: c.paths.to_vec(),
            author: author.to_owned(),
            message: c.message.map(str::to_owned),
            created_at: now_ms(),
            generation: generation as u64 + 1,
            idempotency_key: c.idempotency_key.map(str::to_owned),
        }
        .canonical()?;
        let body = commit.encode()?;
        let id = jennydb_core::object_id(ObjectType::Commit, &body);
        let id_bytes = id.as_bytes().as_slice();
        let (codec, data) = compress(&body);

        let fresh = tx
            .query_opt(
                "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) \
                 VALUES ($1::bytea, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING RETURNING 1",
                &[
                    &id_bytes,
                    &(ObjectType::Commit.tag() as i16),
                    &codec.number(),
                    &(body.len() as i32),
                    &&*data,
                ],
            )
            .await
            .map_err(pg)?
            .is_some();
        // If the commit object already exists, this exact commit was written before and
        // only the branch still has to move.
        if fresh {
            let inserted = tx
                .execute(
                    "INSERT INTO jennydb.commits (id, author, message, generation, idempotency_key, created_at) \
                     VALUES ($1::bytea, $2, $3, $4, $5, 'epoch'::timestamptz + $6 * interval '1 millisecond')",
                    &[
                        &id_bytes,
                        &commit.author,
                        &commit.message,
                        &(commit.generation as i64),
                        &commit.idempotency_key,
                        &(commit.created_at as f64),
                    ],
                )
                .await;
            if let Err(e) = inserted {
                // Two writers used the same idempotency key at the same moment: the
                // other one won, and its commit is the answer.
                let duplicate_key = e.code().is_some_and(|s| s.code() == "23505");
                if duplicate_key && let Some(key) = c.idempotency_key {
                    drop(tx);
                    drop(client);
                    if let Some((id, done)) = self.commit_by_key(author, key).await? {
                        return self.answer_retry(c, author, id, done).await;
                    }
                }
                return Err(from_pg(&e));
            }
            tx.execute(
                "INSERT INTO jennydb.commit_parents (commit_id, ord, parent_id) VALUES ($1::bytea, 0, $2::bytea)",
                &[&id_bytes, &head_bytes],
            )
            .await
            .map_err(pg)?;
            if !commit.adds.is_empty() {
                let adds = bytes_of(&commit.adds);
                tx.execute(
                    "INSERT INTO jennydb.commit_adds (commit_id, node_id) \
                     SELECT $1::bytea, t.id FROM unnest($2::bytea[]) AS t(id)",
                    &[&id_bytes, &adds],
                )
                .await
                .map_err(pg)?;
                // Provenance: who produced each added Node, recorded automatically.
                tx.execute(
                    "INSERT INTO jennydb.attestations (node_id, commit_id, agent, model, session) \
                     SELECT t.id, $1::bytea, $3, $4, $5 FROM unnest($2::bytea[]) AS t(id)",
                    &[&id_bytes, &adds, &commit.author, &who.model, &who.session],
                )
                .await
                .map_err(pg)?;
            }
            if !commit.retracts.is_empty() {
                tx.execute(
                    "INSERT INTO jennydb.commit_retracts (commit_id, node_id) \
                     SELECT $1::bytea, t.id FROM unnest($2::bytea[]) AS t(id)",
                    &[&id_bytes, &bytes_of(&commit.retracts)],
                )
                .await
                .map_err(pg)?;
            }
            if !commit.paths.is_empty() {
                let paths: Vec<&str> = commit.paths.iter().map(|p| p.0.as_str()).collect();
                let targets: Vec<Option<&[u8]>> = commit
                    .paths
                    .iter()
                    .map(|p| p.1.as_ref().map(|id| id.as_bytes().as_slice()))
                    .collect();
                tx.execute(
                    "INSERT INTO jennydb.commit_paths (commit_id, path, node_id) \
                     SELECT $1::bytea, t.path, t.node FROM unnest($2::text[], $3::bytea[]) AS t(path, node)",
                    &[&id_bytes, &paths, &targets],
                )
                .await
                .map_err(pg)?;
            }
        }

        let moved = tx
            .execute(
                "UPDATE jennydb.refs SET commit_id = $2::bytea, updated_at = now() WHERE name = $1",
                &[&c.branch, &id_bytes],
            )
            .await
            .map_err(pg)?;
        if moved != 1 {
            return Err(internal("the locked branch row could not be updated"));
        }
        tx.commit().await.map_err(pg)?;
        Ok(CommitInfo::from_commit(id, commit))
    }
}

struct OneCommit<'a> {
    branch: &'a str,
    adds: &'a [ObjectId],
    retracts: &'a [ObjectId],
    paths: &'a [(String, Option<ObjectId>)],
    message: Option<&'a str>,
    idempotency_key: Option<&'a str>,
    expected_head: Option<ObjectId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_names() {
        for ok in [
            "main",
            "agents/a17/lemma-42",
            "v1.0",
            "a_b/c-d/e.f",
            &"a".repeat(255),
        ] {
            assert!(check_ref_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            "a b",
            "名",
            "a%b",
            "a\nb",
            &"a".repeat(256),
        ] {
            assert_eq!(
                check_ref_name(bad).unwrap_err().code,
                ErrorCode::InvalidArgument,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn hints_follow_the_spec_templates() {
        assert_eq!(
            ref_conflict("plan/current", "agents/a17/t").hint,
            "Path plan/current changed on agents/a17/t. Read it again with jennydb_read, then retry your write."
        );
        assert_eq!(
            ref_protected("main").hint,
            "Write to your own branch (jennydb_branch), then submit it with jennydb_merge."
        );
        assert_eq!(ref_protected("main").message, "Branch 'main' is protected.");
        assert_eq!(
            ref_not_found("x").hint,
            "Create it with jennydb_branch, or list branches with jennydb_status."
        );
        assert_eq!(
            ref_exists("x", "bob").hint,
            "Pick another name, or omit name to get your default branch."
        );
    }
}
