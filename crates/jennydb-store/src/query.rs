//! Reads: resolving names and ids, listing what a branch shows, history, differences,
//! provenance and statistics (SPEC 6.3, section 7).
//!
//! The logic lives in the SQL functions of `migrations/0003_functions.sql`, so that
//! people and agents writing SQL get exactly the same answers as the SDK.

use std::collections::HashMap;

use jennydb_core::content::{Blob, verify_object};
use jennydb_core::{Error, ErrorCode, ObjectId, ObjectType};

use crate::branch::{CommitInfo, DEFAULT_PAGE, MAX_PAGE, Page};
use crate::error::{from_pg, internal};
use crate::{Result, Store};

/// Characters of content shown as a preview.
pub const PREVIEW_CHARS: usize = 500;
/// Shortest id prefix accepted in place of a full id.
pub const MIN_ID_PREFIX: usize = 8;

/// A Node as listings show it: metadata and a short preview, not the content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo {
    pub id: ObjectId,
    pub kind: String,
    pub content_type: String,
    /// Size in bytes of what reading the content returns; `None` without content.
    pub size: Option<u64>,
    /// The attrs as JSON text (`{}` when there are none).
    pub attrs: String,
    pub derived_from: Vec<ObjectId>,
    pub canonical_key: Option<ObjectId>,
    /// The first characters of the content, when it is text. Filled by listings and by
    /// [`Store::node_info`]; `None` for binary content or no content.
    pub preview: Option<String>,
    /// When the Node was first written, Unix milliseconds.
    pub created_at_ms: i64,
}

/// What differs between two refs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Diff {
    pub only_in_a: Vec<ObjectId>,
    pub only_in_b: Vec<ObjectId>,
    /// `(path, node on a, node on b)`; `None` means the path is not set on that side.
    pub path_changes: Vec<(String, Option<ObjectId>, Option<ObjectId>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub produced_bytes: u64,
    pub stored_bytes: u64,
    /// `produced_bytes / stored_bytes`; `None` when nothing is stored.
    pub dedup_ratio: Option<f64>,
    pub objects: u64,
    pub nodes: u64,
    pub commits: u64,
    pub refs: u64,
}

/// Who produced a Node, in which commit (SPEC 3.1: provenance).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attestation {
    pub node_id: ObjectId,
    pub commit_id: ObjectId,
    /// The agent name stated by the writer.
    pub agent: String,
    pub model: Option<String>,
    pub session: Option<String>,
    /// The database role that wrote it; this one cannot be chosen by the writer.
    pub db_user: String,
    pub at_ms: i64,
    /// Who `db_user` is, when an admin has said so (SPEC A.16): display name, kind
    /// (person, agent or service) and the role answerable for it.
    pub principal: Option<(String, String, Option<String>)>,
}

/// One Node found by [`Store::impact`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactItem {
    pub info: NodeInfo,
    /// 1 for a Node derived from the one asked about, 2 for one derived from that, ...
    pub depth: u32,
    /// Whether the ref asked about shows this Node (added and not retracted there).
    pub on_ref: bool,
    /// Whether it is a replaced version there: a path pointed at it before, and none
    /// does now. Listings leave those out.
    pub replaced: bool,
    /// Set when the Node is a link (SPEC A.15).
    pub link: Option<jennydb_core::Link>,
}

/// How a ref treats a Node: see [`Store::standing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Standing {
    /// Added there and not retracted.
    pub visible: bool,
    /// Retracted there.
    pub retracted: bool,
    /// Visible, but only as an old version: a path pointed at it in the history of the
    /// ref, and none does now.
    pub replaced: bool,
}

/// What depends on a Node: see [`Store::impact`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Impact {
    pub node: NodeInfo,
    /// Everything derived from the Node, directly or not, links included, nearest
    /// first, at most the limit asked for.
    pub items: Vec<ImpactItem>,
    /// How many were found in all, before the limit.
    pub total: u64,
}

/// Filters for [`Store::nodes`].
#[derive(Debug, Clone, Default)]
pub struct NodeFilter<'a> {
    pub kind: Option<&'a str>,
    /// A JSON object; a Node matches when its attrs contain it (`{"verified": true}`).
    pub where_attrs: Option<&'a str>,
    /// Only Nodes that a path starting with this text points at, like `chunni/C5/`.
    pub path_prefix: Option<&'a str>,
    /// Leave out replaced versions: Nodes that a path pointed at in the history of the
    /// ref, and that no path points at now. Nodes never named by a path stay.
    pub exclude_replaced: bool,
}

/// One page of the Nodes a ref shows, with one walk over the history (SPEC A.22).
/// Parameters: `$1` commit, `$2` kind, `$3` attrs, `$4` path prefix, `$5` leave out
/// replaced versions, `$6` and `$7` the cursor, `$8` the number of rows.
///
/// The walk is written out rather than taken from `jennydb.ancestors`, so that it is
/// fast on a database whose functions predate migration 6 (LATERAL .. OFFSET 0: see
/// there). NOT IN over an uncorrelated set is hashed; a NOT EXISTS join could become a
/// nested loop, because Postgres underestimates how much a recursive query returns.
const LISTING: &str = "WITH RECURSIVE anc(id) AS ( \
       SELECT $1::bytea \
       UNION \
       SELECT p.parent_id FROM anc CROSS JOIN LATERAL ( \
         SELECT cp.parent_id::bytea AS parent_id FROM jennydb.commit_parents cp \
         WHERE cp.commit_id = anc.id OFFSET 0) p), \
     named AS MATERIALIZED ( \
       SELECT cp.path, cp.node_id::bytea AS node_id, c.generation, anc.id \
       FROM anc JOIN jennydb.commit_paths cp ON cp.commit_id = anc.id \
                JOIN jennydb.commits c ON c.id = anc.id), \
     cur AS MATERIALIZED ( \
       SELECT t.path, t.node_id FROM ( \
         SELECT DISTINCT ON (path) path, node_id FROM named \
         ORDER BY path, generation DESC, id DESC) t \
       WHERE t.node_id IS NOT NULL), \
     vis AS ( \
       SELECT x.node_id::bytea AS id FROM anc JOIN jennydb.commit_adds x ON x.commit_id = anc.id \
       EXCEPT \
       SELECT r.node_id::bytea FROM anc JOIN jennydb.commit_retracts r ON r.commit_id = anc.id), \
     hit AS MATERIALIZED ( \
       SELECT n.id::bytea AS id, n.created_at FROM vis JOIN jennydb.nodes n ON n.id = vis.id \
       WHERE ($2::text IS NULL OR n.kind = $2) \
         AND ($3::text IS NULL OR n.attrs @> $3::text::jsonb) \
         AND ($4::text IS NULL OR n.id::bytea IN \
              (SELECT node_id FROM cur WHERE left(path, length($4)) = $4)) \
         AND (NOT $5::boolean OR n.id::bytea NOT IN \
              (SELECT node_id FROM named WHERE node_id IS NOT NULL \
               EXCEPT SELECT node_id FROM cur))), \
     page AS ( \
       SELECT id, created_at FROM hit \
       WHERE $6::bigint IS NULL OR (created_at, id) \
             < ('epoch'::timestamptz + $6::bigint * interval '1 microsecond', $7::bytea) \
       ORDER BY created_at DESC, id DESC LIMIT $8)";

/// What [`Store::listing`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub page: Page<NodeInfo>,
    /// How many Nodes match, over every page.
    pub total: u64,
    /// The paths set at the ref that point at a Node of the page, by path.
    pub paths: Vec<(String, ObjectId)>,
}

fn ambiguous(what: &str, prefix: &str, candidates: &[ObjectId]) -> Error {
    let list: Vec<String> = candidates.iter().map(|c| c.to_hex()).collect();
    Error::new(
        ErrorCode::AmbiguousId,
        format!("The {what} id prefix '{prefix}' matches more than one {what}."),
        format!("Use a longer id. Candidates: {}.", list.join(", ")),
    )
}

/// Whether `s` can be an id or id prefix: 8 to 64 hex digits (either case).
fn id_prefix(s: &str) -> Option<String> {
    let ok = (MIN_ID_PREFIX..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit());
    ok.then(|| s.to_ascii_lowercase())
}

fn id_from(bytes: &[u8]) -> Result<ObjectId> {
    ObjectId::from_slice(bytes).ok_or_else(|| internal("an id in the database is not 32 bytes"))
}

const NODE_COLUMNS: &str = "n.id::bytea, n.kind, n.content_type, n.payload_size, n.attrs::text, \
     n.canonical_key::bytea, (extract(epoch FROM n.created_at) * 1000000)::bigint, \
     ARRAY(SELECT p.parent::bytea FROM jennydb.node_parents p WHERE p.child = n.id ORDER BY p.ord), \
     n.payload_tag, n.payload_id::bytea";

/// A row of NODE_COLUMNS, plus what is needed to fetch a preview.
struct NodeRow {
    info: NodeInfo,
    created_micros: i64,
    payload: Option<(i16, ObjectId)>,
}

fn node_from(row: &tokio_postgres::Row) -> Result<NodeRow> {
    let created_micros: i64 = row.get(6);
    let parents: Vec<Vec<u8>> = row.get(7);
    let payload = match (row.get::<_, Option<i16>>(8), row.get::<_, Option<&[u8]>>(9)) {
        (Some(tag), Some(id)) => Some((tag, id_from(id)?)),
        _ => None,
    };
    Ok(NodeRow {
        info: NodeInfo {
            id: id_from(row.get(0))?,
            kind: row.get(1),
            content_type: row.get(2),
            size: row.get::<_, Option<i64>>(3).map(|n| n.max(0) as u64),
            attrs: row.get(4),
            derived_from: parents.iter().map(|p| id_from(p)).collect::<Result<_>>()?,
            canonical_key: row.get::<_, Option<&[u8]>>(5).map(id_from).transpose()?,
            preview: None,
            created_at_ms: created_micros.div_euclid(1000),
        },
        created_micros,
        payload,
    })
}

/// The first [`PREVIEW_CHARS`] characters of `bytes` if they are text.
fn preview_of(bytes: &[u8]) -> Option<String> {
    // Enough bytes for 500 characters of any script; cut at a character boundary.
    let head = &bytes[..bytes.len().min(PREVIEW_CHARS * 4)];
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        // Cut in the middle of a character: keep what is valid, if that is nearly all.
        Err(e) if head.len() - e.valid_up_to() < 4 && e.error_len().is_none() => {
            std::str::from_utf8(&head[..e.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return None; // binary data that happens to be valid UTF-8
    }
    Some(text.chars().take(PREVIEW_CHARS).collect())
}

impl Store {
    /// Resolves a branch or tag name, or a commit id (64 hex digits or a prefix of at
    /// least 8), to a commit id.
    pub async fn resolve_commit(&self, ref_or_id: &str) -> Result<ObjectId> {
        let client = self.client().await?;
        let pg = |e: tokio_postgres::Error| from_pg(&e);
        let by_name = client
            .query_opt(
                "SELECT commit_id::bytea FROM jennydb.refs WHERE name = $1",
                &[&ref_or_id],
            )
            .await
            .map_err(pg)?;
        if let Some(row) = by_name {
            return id_from(row.get(0));
        }
        let Some(prefix) = id_prefix(ref_or_id) else {
            return Err(Error::new(
                ErrorCode::RefNotFound,
                format!("There is no branch or tag '{ref_or_id}'."),
                "Create it with jennydb_branch, or list branches with jennydb_status.",
            ));
        };
        let found = self.by_prefix(&client, "commits", &prefix).await?;
        match found.as_slice() {
            [] => Err(Error::new(
                ErrorCode::CommitNotFound,
                format!("There is no commit {ref_or_id}."),
                "Check the id with jennydb_log.",
            )),
            [one] => Ok(*one),
            many => Err(ambiguous("commit", ref_or_id, many)),
        }
    }

    /// Resolves a Node id (64 hex digits or a prefix of at least 8).
    pub async fn resolve_node(&self, id_or_prefix: &str) -> Result<ObjectId> {
        let not_found = || {
            Error::new(
                ErrorCode::NodeNotFound,
                format!("There is no node {id_or_prefix}."),
                "Check the id with jennydb_query.",
            )
        };
        let Some(prefix) = id_prefix(id_or_prefix) else {
            return Err(Error::invalid_argument(
                "node_id",
                format_args!("must be {MIN_ID_PREFIX} to 64 hexadecimal digits"),
            ));
        };
        let client = self.client().await?;
        let found = self.by_prefix(&client, "nodes", &prefix).await?;
        match found.as_slice() {
            [] => Err(not_found()),
            [one] => Ok(*one),
            many => Err(ambiguous("node", id_or_prefix, many)),
        }
    }

    /// Ids in `table` (a fixed name, never user input) that start with `prefix`, at most
    /// five. A range on the primary key, so it uses the index and has no wildcards.
    async fn by_prefix(
        &self,
        client: &deadpool_postgres::Object,
        table: &'static str,
        prefix: &str,
    ) -> Result<Vec<ObjectId>> {
        let sql = format!(
            "SELECT id::bytea FROM jennydb.{table} \
             WHERE id >= decode(rpad($1, 64, '0'), 'hex') AND id <= decode(rpad($1, 64, 'f'), 'hex') \
             ORDER BY id LIMIT 5"
        );
        let rows = client
            .query(&sql, &[&prefix])
            .await
            .map_err(|e| from_pg(&e))?;
        rows.iter().map(|r| id_from(r.get(0))).collect()
    }

    /// The most recent `limit` commits reachable from a ref, newest first.
    pub async fn log(&self, ref_or_id: &str, limit: usize) -> Result<Vec<CommitInfo>> {
        let head = self.resolve_commit(ref_or_id).await?;
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT id, author, message, generation, \
                        (extract(epoch FROM created_at) * 1000)::bigint, parents \
                 FROM jennydb.log($1, $2)",
                &[&head.to_hex(), &(limit.min(MAX_PAGE * 20) as i32)],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        rows.iter()
            .map(|r| {
                let parents: Vec<Vec<u8>> = r.get(5);
                Ok(CommitInfo {
                    id: id_from(r.get(0))?,
                    parents: parents.iter().map(|p| id_from(p)).collect::<Result<_>>()?,
                    author: r.get(1),
                    message: r.get(2),
                    generation: r.get::<_, i64>(3).max(0) as u64,
                    created_at_ms: r.get::<_, i64>(4).max(0) as u64,
                })
            })
            .collect()
    }

    /// The Nodes visible at a ref, newest first, with previews. `cursor` is the
    /// `next_cursor` of the previous page.
    pub async fn nodes(
        &self,
        ref_or_id: &str,
        filter: &NodeFilter<'_>,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<Page<NodeInfo>> {
        let listing = self.listing(ref_or_id, filter, limit, cursor).await?;
        Ok(listing.page)
    }

    /// A page of [`Store::nodes`] with the total and the paths of its Nodes, all from
    /// one statement and so from one state of the database.
    pub async fn listing(
        &self,
        ref_or_id: &str,
        filter: &NodeFilter<'_>,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<Listing> {
        let head = self.resolve_commit(ref_or_id).await?;
        let limit = if limit == 0 {
            DEFAULT_PAGE
        } else {
            limit.min(MAX_PAGE)
        };
        if let Some(w) = filter.where_attrs
            && !matches!(
                jennydb_core::json::parse(w.as_bytes()),
                Ok(jennydb_core::json::Json::Object(_))
            )
        {
            return Err(Error::invalid_argument(
                "where",
                "must be a JSON object, like {\"verified\": true}",
            ));
        }
        // The cursor is "<microseconds>:<node id>" of the last row of the previous page.
        let after: Option<(i64, ObjectId)> = match cursor {
            None => None,
            Some(c) => Some(
                c.split_once(':')
                    .and_then(|(t, id)| Some((t.parse().ok()?, ObjectId::from_hex(id)?)))
                    // Microseconds between 1970 and the year 10000: what a listing can
                    // have returned, and what Postgres can turn back into a time.
                    .filter(|(t, _): &(i64, ObjectId)| (0..=253_402_300_800_000_000).contains(t))
                    .ok_or_else(|| {
                        Error::invalid_argument(
                            "cursor",
                            "is not a cursor returned by this listing",
                        )
                    })?,
            ),
        };
        let path_prefix = Self::path_prefix(filter)?;
        let sql = format!(
            "{LISTING} SELECT {NODE_COLUMNS}, t.total, \
                    ARRAY(SELECT cur.path FROM cur WHERE cur.node_id = n.id::bytea ORDER BY cur.path) \
             FROM (SELECT count(*) AS total FROM hit) t \
             LEFT JOIN (page JOIN jennydb.nodes n ON n.id = page.id) ON true \
             ORDER BY page.created_at DESC, page.id DESC"
        );
        let rows = {
            let client = self.client().await?;
            client
                .query(
                    &sql,
                    &[
                        &head.as_bytes().as_slice(),
                        &filter.kind,
                        &filter.where_attrs,
                        &path_prefix,
                        &filter.exclude_replaced,
                        &after.as_ref().map(|a| a.0),
                        &after.as_ref().map(|a| a.1.as_bytes().as_slice()),
                        &(limit as i64 + 1),
                    ],
                )
                .await
                .map_err(|e| from_pg(&e))?
        };
        let total = rows
            .first()
            .map_or(0, |r| r.get::<_, i64>(10).max(0) as u64);
        let mut found = Vec::new();
        let mut paths = Vec::new();
        for row in rows
            .iter()
            .filter(|r| r.get::<_, Option<&[u8]>>(0).is_some())
        {
            let node = node_from(row)?;
            if found.len() < limit {
                paths.extend(
                    row.get::<_, Vec<String>>(11)
                        .into_iter()
                        .map(|p| (p, node.info.id)),
                );
            }
            found.push(node);
        }
        paths.sort();
        let next_cursor = if found.len() > limit {
            found.truncate(limit);
            found
                .last()
                .map(|r| format!("{}:{}", r.created_micros, r.info.id))
        } else {
            None
        };
        self.add_previews(&mut found).await?;
        let items = found.into_iter().map(|r| r.info).collect();
        Ok(Listing {
            page: Page { items, next_cursor },
            total,
            paths,
        })
    }

    /// The path prefix of a filter, checked like a path: what a path can start with.
    fn path_prefix(filter: &NodeFilter<'_>) -> Result<Option<String>> {
        let Some(prefix) = filter.path_prefix.filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        if prefix.chars().any(char::is_control) || prefix.len() > 1024 {
            return Err(Error::invalid_argument(
                "path_prefix",
                "must be the beginning of a path, like \"chunni/C5/\"",
            ));
        }
        Ok(Some(jennydb_core::text::nfc(prefix).into_owned()))
    }

    /// How many Nodes [`Store::nodes`] would list in all, over every page.
    pub async fn count_nodes(&self, ref_or_id: &str, filter: &NodeFilter<'_>) -> Result<u64> {
        Ok(self.listing(ref_or_id, filter, 1, None).await?.total)
    }

    /// The paths set at a ref that point at one of `nodes`, as (path, node), by path.
    pub async fn paths_of(
        &self,
        ref_or_id: &str,
        nodes: &[ObjectId],
    ) -> Result<Vec<(String, ObjectId)>> {
        if nodes.is_empty() {
            return Ok(Vec::new());
        }
        let head = self.resolve_commit(ref_or_id).await?;
        let keys: Vec<&[u8]> = nodes.iter().map(|id| id.as_bytes().as_slice()).collect();
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT path, node_id FROM jennydb.paths_at($1) \
                 WHERE node_id = ANY($2::bytea[]) ORDER BY path",
                &[&head.to_hex(), &keys],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        rows.iter()
            .map(|r| Ok((r.get(0), id_from(r.get(1))?)))
            .collect()
    }

    /// Paths set at a ref that look like `path`, best first: the ones sharing the most
    /// leading segments, then the ones ending the same way. For "nothing at this path"
    /// errors, so that the next try is not a guess.
    pub async fn similar_paths(
        &self,
        ref_or_id: &str,
        path: &str,
        max: usize,
    ) -> Result<Vec<String>> {
        let head = self.resolve_commit(ref_or_id).await?;
        let client = self.client().await?;
        let rows = client
            .query("SELECT path FROM jennydb.paths_at($1)", &[&head.to_hex()])
            .await
            .map_err(|e| from_pg(&e))?;
        let wanted: Vec<&str> = path.split('/').collect();
        let lower = path.to_lowercase();
        let mut scored: Vec<(usize, String)> = rows
            .iter()
            .filter_map(|r| {
                let candidate: String = r.get(0);
                let segments: Vec<&str> = candidate.split('/').collect();
                let shared = wanted
                    .iter()
                    .zip(&segments)
                    .take_while(|(a, b)| a == b)
                    .count();
                let same_end = wanted.last() == segments.last() && wanted.len() == segments.len();
                let same_case = candidate.to_lowercase() == lower;
                let score = shared * 4 + usize::from(same_end) * 2 + usize::from(same_case) * 8;
                (score > 0).then_some((score, candidate))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Ok(scored.into_iter().take(max).map(|(_, p)| p).collect())
    }

    /// One Node's metadata and preview. `NODE_NOT_FOUND` if there is no such Node.
    pub async fn node_info(&self, id: &ObjectId) -> Result<NodeInfo> {
        let mut found = self.node_rows(std::slice::from_ref(id)).await?;
        if found.is_empty() {
            return Err(Error::new(
                ErrorCode::NodeNotFound,
                format!("There is no node {id}."),
                "Check the id with jennydb_query.",
            ));
        }
        self.add_previews(&mut found).await?;
        Ok(found.remove(0).info)
    }

    /// Metadata and previews of several Nodes, in no particular order. Ids that do not
    /// exist are left out.
    pub async fn node_infos(&self, ids: &[ObjectId]) -> Result<Vec<NodeInfo>> {
        let mut found = Vec::new();
        for batch in ids.chunks(MAX_PAGE) {
            let mut rows = self.node_rows(batch).await?;
            self.add_previews(&mut rows).await?;
            found.extend(rows.into_iter().map(|r| r.info));
        }
        Ok(found)
    }

    async fn node_rows(&self, ids: &[ObjectId]) -> Result<Vec<NodeRow>> {
        let keys: Vec<&[u8]> = ids.iter().map(|id| id.as_bytes().as_slice()).collect();
        let sql =
            format!("SELECT {NODE_COLUMNS} FROM jennydb.nodes n WHERE n.id = ANY($1::bytea[])");
        let client = self.client().await?;
        let rows = client
            .query(&sql, &[&keys])
            .await
            .map_err(|e| from_pg(&e))?;
        rows.iter().map(node_from).collect()
    }

    /// Fills in the previews: the first characters of each Node's stored content, read
    /// from its first chunk only. For split JSON this is the stored document, in which a
    /// long string appears as its `$jref` reference.
    async fn add_previews(&self, rows: &mut [NodeRow]) -> Result<()> {
        let client = self.client().await?;
        let fetch = |ids: Vec<ObjectId>| {
            let client = &client;
            async move {
                let keys: Vec<&[u8]> = ids.iter().map(|id| id.as_bytes().as_slice()).collect();
                let found = client
                    .query(
                        "SELECT id::bytea, kind, codec, raw_size, data FROM jennydb.objects \
                         WHERE id = ANY($1::bytea[])",
                        &[&keys],
                    )
                    .await
                    .map_err(|e| from_pg(&e))?;
                let mut out: HashMap<ObjectId, Vec<u8>> = HashMap::new();
                for row in found {
                    let id = id_from(row.get(0))?;
                    let kind = ObjectType::from_tag(row.get::<_, i16>(1) as u8)
                        .ok_or_else(|| Error::corrupt(&id, "unknown object kind"))?;
                    let raw = jennydb_core::compress::load_object(
                        &id,
                        kind,
                        row.get(2),
                        row.get::<_, i32>(3).max(0) as usize,
                        row.get(4),
                    )?;
                    out.insert(id, raw);
                }
                Ok::<_, Error>(out)
            }
        };
        // Chunk payloads directly; for Blob payloads, the manifest first, then chunk one.
        let first: Vec<ObjectId> = rows.iter().filter_map(|r| r.payload.map(|p| p.1)).collect();
        let mut have = fetch(first).await?;
        let mut first_chunk: HashMap<ObjectId, ObjectId> = HashMap::new();
        for row in rows.iter() {
            if let Some((2, blob_id)) = row.payload
                && let Some(body) = have.get(&blob_id)
            {
                verify_object(&blob_id, ObjectType::Blob, body)?;
                if let Some(chunk) = Blob::decode(body)?.chunks.first() {
                    first_chunk.insert(blob_id, *chunk);
                }
            }
        }
        let chunks: Vec<ObjectId> = first_chunk
            .values()
            .copied()
            .filter(|c| !have.contains_key(c))
            .collect();
        have.extend(fetch(chunks).await?);
        for row in rows.iter_mut() {
            let bytes = match row.payload {
                Some((1, chunk)) => have.get(&chunk),
                Some((_, blob)) => first_chunk.get(&blob).and_then(|c| have.get(c)),
                None => None,
            };
            row.info.preview = bytes.and_then(|b| preview_of(b));
        }
        Ok(())
    }

    /// The Node a named path points at on a ref, or `None`.
    pub async fn path(&self, ref_or_id: &str, path: &str) -> Result<Option<ObjectId>> {
        let head = self.resolve_commit(ref_or_id).await?;
        let path = jennydb_core::text::canonical_path(path)?;
        let client = self.client().await?;
        let row = client
            .query_one("SELECT jennydb.path_at($1, $2)", &[&head.to_hex(), &path])
            .await
            .map_err(|e| from_pg(&e))?;
        row.get::<_, Option<&[u8]>>(0).map(id_from).transpose()
    }

    /// What differs between two refs.
    pub async fn diff(&self, a: &str, b: &str) -> Result<Diff> {
        let (a, b) = (self.resolve_commit(a).await?, self.resolve_commit(b).await?);
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT change, node_id, path, a_node, b_node FROM jennydb.diff($1, $2) \
                 ORDER BY change, node_id, path",
                &[&a.to_hex(), &b.to_hex()],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        let mut diff = Diff::default();
        for row in rows {
            let opt = |i: usize| row.get::<_, Option<&[u8]>>(i).map(id_from).transpose();
            match row.get::<_, &str>(0) {
                "only_in_a" => diff.only_in_a.extend(opt(1)?),
                "only_in_b" => diff.only_in_b.extend(opt(1)?),
                _ => diff.path_changes.push((row.get(2), opt(3)?, opt(4)?)),
            }
        }
        Ok(diff)
    }

    /// Where a Node came from: the Node (depth 0) and the Nodes it was derived from,
    /// level by level, up to `depth`. A source that was never written to this database
    /// is skipped.
    pub async fn derivation(&self, node: &ObjectId, depth: u32) -> Result<Vec<(NodeInfo, u32)>> {
        let levels = {
            let client = self.client().await?;
            client
                .query(
                    "SELECT node_id, depth FROM jennydb.derivation($1::bytea, $2)",
                    &[&node.as_bytes().as_slice(), &(depth.min(1000) as i32)],
                )
                .await
                .map_err(|e| from_pg(&e))?
        };
        let mut order: Vec<(ObjectId, u32)> = Vec::new();
        for row in &levels {
            order.push((id_from(row.get(0))?, row.get::<_, i32>(1).max(0) as u32));
        }
        let ids: Vec<ObjectId> = order.iter().map(|o| o.0).collect();
        let mut infos: HashMap<ObjectId, NodeInfo> = self
            .node_infos(&ids)
            .await?
            .into_iter()
            .map(|info| (info.id, info))
            .collect();
        if !infos.contains_key(node) {
            return Err(Error::new(
                ErrorCode::NodeNotFound,
                format!("There is no node {node}."),
                "Check the id with jennydb_query.",
            ));
        }
        Ok(order
            .into_iter()
            .filter_map(|(id, d)| infos.remove(&id).map(|info| (info, d)))
            .collect())
    }

    /// How a ref treats each of the given Nodes. "Replaced" means the same as in
    /// [`NodeFilter::exclude_replaced`].
    pub async fn standing(
        &self,
        reference: &str,
        nodes: &[ObjectId],
    ) -> Result<HashMap<ObjectId, Standing>> {
        let head = self.resolve_commit(reference).await?.to_hex();
        let keys: Vec<&[u8]> = nodes.iter().map(|id| id.as_bytes().as_slice()).collect();
        let client = self.client().await?;
        client
            .query(
                "WITH anc AS MATERIALIZED (SELECT id FROM jennydb.ancestors(jennydb.resolve($1))), \
                 cur AS MATERIALIZED (SELECT node_id FROM jennydb.paths_at($1)), \
                 ids AS (SELECT DISTINCT id FROM unnest($2::bytea[]) AS u(id)) \
                 SELECT i.id, \
                   EXISTS (SELECT 1 FROM jennydb.commit_adds x JOIN anc ON x.commit_id = anc.id \
                           WHERE x.node_id = i.id), \
                   EXISTS (SELECT 1 FROM jennydb.commit_retracts r JOIN anc ON r.commit_id = anc.id \
                           WHERE r.node_id = i.id), \
                   EXISTS (SELECT 1 FROM jennydb.commit_paths p JOIN anc ON p.commit_id = anc.id \
                           WHERE p.node_id = i.id) \
                   AND NOT EXISTS (SELECT 1 FROM cur WHERE cur.node_id = i.id) \
                 FROM ids i",
                &[&head, &keys],
            )
            .await
            .map_err(|e| from_pg(&e))?
            .iter()
            .map(|row| {
                let (added, retracted, unnamed): (bool, bool, bool) =
                    (row.get(1), row.get(2), row.get(3));
                let visible = added && !retracted;
                Ok((
                    id_from(row.get(0))?,
                    Standing {
                        visible,
                        retracted,
                        replaced: visible && unnamed,
                    },
                ))
            })
            .collect()
    }

    /// What depends on a Node: every Node derived from it, directly or through others,
    /// up to `depth` levels, on any branch. Links to and from it are among them, since a
    /// link is derived from both of its ends. `on_ref` tells which ones `reference`
    /// shows. Nearest first, at most `limit`.
    pub async fn impact(
        &self,
        reference: &str,
        node: &ObjectId,
        depth: u32,
        limit: usize,
    ) -> Result<Impact> {
        let head = self.resolve_commit(reference).await?;
        let root = self.node_info(node).await?;
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT node_id, depth FROM jennydb.dependents($1::bytea, $2) WHERE depth > 0",
                &[&node.as_bytes().as_slice(), &(depth.min(1000) as i32)],
            )
            .await
            .map_err(|e| {
                if e.code().is_some_and(|c| c.code() == "42883") {
                    return crate::error::needs_upgrade("finding what depends on a fact", 4);
                }
                from_pg(&e)
            })?;
        let total = rows.len() as u64;
        let mut order: Vec<(ObjectId, u32)> = Vec::new();
        for row in rows.iter().take(limit) {
            order.push((id_from(row.get(0))?, row.get::<_, i32>(1).max(0) as u32));
        }
        let ids: Vec<ObjectId> = order.iter().map(|o| o.0).collect();
        drop(client);
        let standing = self.standing(&head.to_hex(), &ids).await?;
        let mut infos: HashMap<ObjectId, NodeInfo> = self
            .node_infos(&ids)
            .await?
            .into_iter()
            .map(|info| (info.id, info))
            .collect();
        let items = order
            .into_iter()
            .filter_map(|(id, depth)| {
                let info = infos.remove(&id)?;
                let link = jennydb_core::Link::of(&info.kind, &info.attrs, &info.derived_from);
                let standing = standing.get(&id).copied().unwrap_or_default();
                Some(ImpactItem {
                    on_ref: standing.visible,
                    replaced: standing.replaced,
                    info,
                    depth,
                    link,
                })
            })
            .collect();
        Ok(Impact {
            node: root,
            items,
            total,
        })
    }

    /// The attestations of the given Nodes, oldest first, with who their database role
    /// is when the principals table says so.
    pub async fn attestations(&self, nodes: &[ObjectId]) -> Result<Vec<Attestation>> {
        let keys: Vec<&[u8]> = nodes.iter().map(|id| id.as_bytes().as_slice()).collect();
        let client = self.client().await?;
        const COLUMNS: &str = "a.node_id::bytea, a.commit_id::bytea, a.agent, a.model, a.session, \
             a.db_user, (extract(epoch FROM a.at) * 1000)::bigint";
        let with_principals = format!(
            "SELECT {COLUMNS}, p.display_name, p.kind, p.responsible \
             FROM jennydb.attestations a LEFT JOIN jennydb.principals p ON p.role = a.db_user \
             WHERE a.node_id = ANY($1::bytea[]) ORDER BY a.at, a.commit_id"
        );
        let rows = match client.query(&with_principals, &[&keys]).await {
            Ok(rows) => rows,
            // Before migration 5 there is no principals table.
            Err(e) if e.code().is_some_and(|c| c.code() == "42P01") => client
                .query(
                    &format!(
                        "SELECT {COLUMNS}, NULL::text, NULL::text, NULL::text \
                         FROM jennydb.attestations a \
                         WHERE a.node_id = ANY($1::bytea[]) ORDER BY a.at, a.commit_id"
                    ),
                    &[&keys],
                )
                .await
                .map_err(|e| from_pg(&e))?,
            Err(e) => return Err(from_pg(&e)),
        };
        rows.iter()
            .map(|r| {
                Ok(Attestation {
                    node_id: id_from(r.get(0))?,
                    commit_id: id_from(r.get(1))?,
                    agent: r.get(2),
                    model: r.get(3),
                    session: r.get(4),
                    db_user: r.get(5),
                    at_ms: r.get(6),
                    principal: r
                        .get::<_, Option<String>>(7)
                        .map(|name| (name, r.get(8), r.get(9))),
                })
            })
            .collect()
    }

    /// Deduplication statistics.
    pub async fn stats(&self) -> Result<Stats> {
        let client = self.client().await?;
        let row = client
            .query_one(
                "SELECT produced_bytes::float8, stored_bytes::float8, dedup_ratio::float8, \
                        objects, nodes, commits, refs FROM jennydb.stats()",
                &[],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        let count = |i: usize| row.get::<_, i64>(i).max(0) as u64;
        Ok(Stats {
            produced_bytes: row.get::<_, f64>(0) as u64,
            stored_bytes: row.get::<_, f64>(1) as u64,
            dedup_ratio: row.get(2),
            objects: count(3),
            nodes: count(4),
            commits: count(5),
            refs: count(6),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews() {
        assert_eq!(preview_of(b"hello").as_deref(), Some("hello"));
        assert_eq!(
            preview_of("引理 42\n第二行".as_bytes()).as_deref(),
            Some("引理 42\n第二行")
        );
        let long = "字".repeat(2000);
        let p = preview_of(long.as_bytes()).unwrap();
        assert_eq!(p.chars().count(), PREVIEW_CHARS);
        // Binary content has no preview, even when it happens to be valid UTF-8.
        assert_eq!(preview_of(&[0xff, 0xfe, 0x00, 0x01]), None);
        assert_eq!(preview_of(b"PK\x03\x04\x00\x00"), None);
        assert_eq!(preview_of(b"").as_deref(), Some(""));
    }

    #[test]
    fn id_prefixes() {
        assert_eq!(id_prefix("A90FB768").as_deref(), Some("a90fb768"));
        assert_eq!(id_prefix(&"0".repeat(64)).map(|s| s.len()), Some(64));
        for bad in [
            "a90fb76",
            "main",
            "a90fb76g",
            &"0".repeat(65),
            "a90f_768",
            "a90f%768",
        ] {
            assert_eq!(id_prefix(bad), None, "{bad}");
        }
    }

    #[test]
    fn ambiguity_lists_the_candidates() {
        let (a, b) = (
            ObjectId::from_bytes([0xab; 32]),
            ObjectId::from_bytes([0xac; 32]),
        );
        let e = ambiguous("node", "abababab", &[a, b]);
        assert_eq!(e.code, ErrorCode::AmbiguousId);
        assert_eq!(e.hint, format!("Use a longer id. Candidates: {a}, {b}."));
    }
}
