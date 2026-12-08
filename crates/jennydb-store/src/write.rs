//! The write path (SPEC 6.1) and the matching verified reads.
//!
//! [`Store::write_nodes`] takes Nodes prepared by `jennydb_core::prepare_node` and makes
//! them exist in the database: objects, object references, and the query rows for the
//! Nodes. It is idempotent, so it is safe to retry and safe to run from many writers at
//! once: identical content ends up stored exactly once.
//!
//! SPEC-GAP: the spec sketches the upload as a binary COPY into a temporary table
//! followed by `INSERT .. SELECT .. ON CONFLICT DO NOTHING`. This implementation sends
//! the rows as array parameters to a single `INSERT .. SELECT FROM unnest(..) ON
//! CONFLICT DO NOTHING`, which has the same result and is kinder to the database: no
//! TEMP privilege, no catalog churn from a temporary table per write, and it works
//! through a transaction-mode connection pooler.
//!
//! Rules that come from the permission hardening (SPEC appendix A.2):
//! - query rows for a Node are written only by the transaction that inserts the Node's
//!   `nodes` row (the database enforces this for `node_parents`);
//! - when a Node already exists, its query rows are compared with what this writer
//!   would have written, and a difference is `CORRUPT_OBJECT`: somebody stored a lying
//!   row under that id.

use std::collections::{HashMap, HashSet};

use jennydb_core::compress::{Codec, compress, decompress};
use jennydb_core::content::Blob;
use jennydb_core::node::DEFAULT_CONTENT_TYPE;
use jennydb_core::split::json_refs;
use jennydb_core::{
    ContentRef, ContentTag, Error, ErrorCode, Node, ObjectId, ObjectType, PayloadEncoding,
    PendingObject, PreparedNode, read_payload,
};

use crate::error::from_pg;
use crate::{Result, Store};

/// Upper bound on the bytes sent in one INSERT of objects.
const BATCH_BYTES: usize = 8 << 20;
/// Upper bound on the rows sent in one statement.
const BATCH_ROWS: usize = 5000;

/// What a write did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WriteReport {
    /// Objects this call stored.
    pub new_objects: usize,
    /// Objects that were already stored (deduplicated).
    pub existing_objects: usize,
    /// Nodes whose query rows this call wrote.
    pub new_nodes: usize,
    /// Uncompressed bytes of the objects this call stored.
    pub new_raw_bytes: u64,
    /// Bytes actually stored for them, after compression.
    pub new_stored_bytes: u64,
}

fn node_not_found(id: &str) -> Error {
    Error::new(
        ErrorCode::NodeNotFound,
        format!("There is no node {id}."),
        "Check the id with jennydb_query.",
    )
}

/// One row of the `nodes` table, as this writer would write it.
struct NodeRow<'a> {
    id: &'a ObjectId,
    node: &'a Node,
    payload_size: Option<i64>,
}

/// The size of the content a Node's payload refers to: the length of the Chunk, or the
/// total length recorded in the Blob.
///
/// SPEC-GAP: `nodes.payload_size` is the length of the *stored* payload content. For
/// split JSON that is the JCS document with its long strings moved out, not the length
/// a read returns. Defined this way so the column can be recomputed from the objects.
fn stored_payload_size(
    reference: &ContentRef,
    objects: &HashMap<ObjectId, &PendingObject>,
) -> Result<i64> {
    let object = objects
        .get(&reference.id)
        .ok_or_else(|| crate::error::internal("a prepared node is missing its payload object"))?;
    let len = match reference.tag {
        ContentTag::Chunk => object.body.len() as u64,
        ContentTag::Blob => Blob::decode(&object.body)?.total_len,
    };
    Ok(len as i64)
}

impl Store {
    /// Stores prepared Nodes and everything they need. Idempotent; all in one
    /// transaction.
    pub async fn write_nodes(&self, nodes: &[PreparedNode]) -> Result<WriteReport> {
        let pg = |e: tokio_postgres::Error| from_pg(&e);

        // Every object once, in first-seen order.
        let mut by_id: HashMap<ObjectId, &PendingObject> = HashMap::new();
        let mut objects: Vec<&PendingObject> = Vec::new();
        for object in nodes.iter().flat_map(|n| &n.objects) {
            if by_id.insert(object.id, object).is_none() {
                objects.push(object);
            }
        }
        let mut rows: Vec<NodeRow<'_>> = Vec::new();
        let mut seen_nodes = HashSet::new();
        for prepared in nodes {
            if !seen_nodes.insert(prepared.id) {
                continue;
            }
            let payload_size = match &prepared.node.payload {
                Some(p) => Some(stored_payload_size(&p.content, &by_id)?),
                None => None,
            };
            rows.push(NodeRow {
                id: &prepared.id,
                node: &prepared.node,
                payload_size,
            });
        }
        if objects.is_empty() {
            return Ok(WriteReport::default());
        }

        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg)?;
        let mut report = WriteReport::default();

        // ---- 1. Which objects are already there? ---------------------------------------
        let mut existing: HashMap<ObjectId, (i16, i32, String)> = HashMap::new();
        for batch in objects.chunks(BATCH_ROWS) {
            let ids: Vec<&[u8]> = batch.iter().map(|o| o.id.as_bytes().as_slice()).collect();
            let found = tx
                .query(
                    "SELECT id::bytea, kind, raw_size, db_user FROM jennydb.objects \
                     WHERE id = ANY($1::bytea[])",
                    &[&ids],
                )
                .await
                .map_err(pg)?;
            for row in found {
                let id = ObjectId::from_slice(row.get::<_, &[u8]>(0))
                    .ok_or_else(|| crate::error::internal("an object id is not 32 bytes"))?;
                existing.insert(id, (row.get(1), row.get(2), row.get(3)));
            }
        }
        // A cheap check of what is there: same kind, same size. (The bytes themselves
        // are verified by every read.)
        for object in &objects {
            if let Some((kind, raw_size, db_user)) = existing.get(&object.id)
                && (*kind != object.object_type.tag() as i16
                    || *raw_size as usize != object.body.len())
            {
                return Err(Error::corrupt(
                    &object.id,
                    format_args!(
                        "it is already stored with a different kind or size (written by database role '{db_user}')"
                    ),
                ));
            }
        }

        // ---- 2. Upload the missing objects ---------------------------------------------
        let missing: Vec<&PendingObject> = objects
            .iter()
            .copied()
            .filter(|o| !existing.contains_key(&o.id))
            .collect();
        let mut inserted: HashSet<ObjectId> = HashSet::new();
        let mut start = 0;
        while start < missing.len() {
            let (mut ids, mut kinds, mut codecs, mut sizes, mut datas) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let mut bytes = 0;
            let mut end = start;
            while end < missing.len()
                && end - start < BATCH_ROWS
                && (bytes < BATCH_BYTES || end == start)
            {
                let object = missing[end];
                let (codec, data) = compress(&object.body);
                bytes += data.len();
                ids.push(object.id.as_bytes().as_slice());
                kinds.push(object.object_type.tag() as i16);
                codecs.push(codec.number());
                sizes.push(object.body.len() as i32);
                datas.push(data);
                end += 1;
            }
            let data_refs: Vec<&[u8]> = datas.iter().map(|d| &**d).collect();
            let stored = tx
                .query(
                    "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) \
                     SELECT * FROM unnest($1::bytea[], $2::int2[], $3::int2[], $4::int4[], $5::bytea[]) \
                     ON CONFLICT (id) DO NOTHING RETURNING id::bytea, raw_size, octet_length(data)",
                    &[&ids, &kinds, &codecs, &sizes, &data_refs],
                )
                .await
                .map_err(pg)?;
            for row in stored {
                if let Some(id) = ObjectId::from_slice(row.get::<_, &[u8]>(0)) {
                    inserted.insert(id);
                    report.new_raw_bytes += row.get::<_, i32>(1) as u64;
                    report.new_stored_bytes += row.get::<_, i32>(2) as u64;
                }
            }
            start = end;
        }
        report.new_objects = inserted.len();
        report.existing_objects = objects.len() - inserted.len();

        // ---- 3. References of the objects we stored (for garbage collection) -----------
        let (mut srcs, mut dsts): (Vec<&[u8]>, Vec<&[u8]>) = (Vec::new(), Vec::new());
        for object in objects.iter().filter(|o| inserted.contains(&o.id)) {
            for target in &object.refs {
                srcs.push(object.id.as_bytes());
                dsts.push(target.as_bytes());
            }
        }
        for (s, d) in srcs.chunks(BATCH_ROWS).zip(dsts.chunks(BATCH_ROWS)) {
            tx.execute(
                "INSERT INTO jennydb.object_refs (src, dst) \
                 SELECT * FROM unnest($1::bytea[], $2::bytea[]) ON CONFLICT DO NOTHING",
                &[&s, &d],
            )
            .await
            .map_err(pg)?;
        }

        // ---- 4. Query rows for the Nodes ----------------------------------------------
        for batch in rows.chunks(BATCH_ROWS) {
            let ids: Vec<&[u8]> = batch.iter().map(|r| r.id.as_bytes().as_slice()).collect();
            let kinds: Vec<&str> = batch.iter().map(|r| r.node.kind.as_str()).collect();
            let content_types: Vec<&str> = batch
                .iter()
                .map(|r| {
                    r.node
                        .payload
                        .as_ref()
                        .map_or(DEFAULT_CONTENT_TYPE, |p| p.content_type())
                })
                .collect();
            let tags: Vec<Option<i16>> = batch
                .iter()
                .map(|r| r.node.payload.as_ref().map(|p| p.content.tag as i16))
                .collect();
            let payload_ids: Vec<Option<&[u8]>> = batch
                .iter()
                .map(|r| {
                    r.node
                        .payload
                        .as_ref()
                        .map(|p| p.content.id.as_bytes().as_slice())
                })
                .collect();
            let payload_sizes: Vec<Option<i64>> = batch.iter().map(|r| r.payload_size).collect();
            let attrs: Vec<&str> = batch
                .iter()
                .map(|r| r.node.attrs.as_deref().unwrap_or("{}"))
                .collect();
            let keys: Vec<Option<&[u8]>> = batch
                .iter()
                .map(|r| {
                    r.node
                        .canonical_key
                        .as_ref()
                        .map(|k| k.as_bytes().as_slice())
                })
                .collect();
            // The derivation sources of each Node as one byte string, for comparison.
            let parents: Vec<Vec<u8>> = batch
                .iter()
                .map(|r| {
                    r.node
                        .derived_from
                        .iter()
                        .flat_map(|p| p.as_bytes().iter().copied())
                        .collect()
                })
                .collect();
            let params: [&(dyn tokio_postgres::types::ToSql + Sync); 9] = [
                &ids,
                &kinds,
                &content_types,
                &tags,
                &payload_ids,
                &payload_sizes,
                &attrs,
                &keys,
                &parents,
            ];
            const NODE_VALUES: &str = "unnest($1::bytea[], $2::text[], $3::text[], $4::int2[], $5::bytea[], \
                 $6::int8[], $7::text[], $8::bytea[], $9::bytea[]) \
                 AS t(id, kind, content_type, payload_tag, payload_id, payload_size, attrs, canonical_key, parents)";

            let new_rows = tx
                .query(
                    &format!(
                        "INSERT INTO jennydb.nodes \
                           (id, kind, content_type, payload_tag, payload_id, payload_size, attrs, canonical_key) \
                         SELECT id, kind, content_type, payload_tag, payload_id, payload_size, \
                                attrs::jsonb, canonical_key \
                         FROM {NODE_VALUES} \
                         ON CONFLICT (id) DO NOTHING RETURNING id::bytea"
                    ),
                    &params,
                )
                .await
                .map_err(pg)?;
            let new_ids: HashSet<ObjectId> = new_rows
                .iter()
                .filter_map(|r| ObjectId::from_slice(r.get::<_, &[u8]>(0)))
                .collect();
            report.new_nodes += new_ids.len();

            // Derivation sources, only for the Nodes whose row this transaction wrote.
            let (mut children, mut ords, mut sources): (Vec<&[u8]>, Vec<i16>, Vec<&[u8]>) =
                (Vec::new(), Vec::new(), Vec::new());
            for row in batch.iter().filter(|r| new_ids.contains(r.id)) {
                for (ord, parent) in row.node.derived_from.iter().enumerate() {
                    children.push(row.id.as_bytes());
                    ords.push(ord as i16);
                    sources.push(parent.as_bytes());
                }
            }
            for ((c, o), p) in children
                .chunks(BATCH_ROWS)
                .zip(ords.chunks(BATCH_ROWS))
                .zip(sources.chunks(BATCH_ROWS))
            {
                tx.execute(
                    "INSERT INTO jennydb.node_parents (child, ord, parent) \
                     SELECT * FROM unnest($1::bytea[], $2::int2[], $3::bytea[])",
                    &[&c, &o, &p],
                )
                .await
                .map_err(pg)?;
            }

            // Nodes that were already there must look exactly like what we would write.
            if new_ids.len() < batch.len() {
                let liar = tx
                    .query_opt(
                        &format!(
                            "SELECT t.id, n.db_user FROM {NODE_VALUES} JOIN jennydb.nodes n ON n.id = t.id \
                             WHERE (n.kind, n.content_type, n.payload_tag, n.payload_id::bytea, n.payload_size, \
                                    n.attrs, n.canonical_key::bytea) \
                                   IS DISTINCT FROM \
                                   (t.kind, t.content_type, t.payload_tag, t.payload_id, t.payload_size, \
                                    t.attrs::jsonb, t.canonical_key) \
                                OR coalesce((SELECT string_agg(p.parent::bytea, ''::bytea ORDER BY p.ord) \
                                             FROM jennydb.node_parents p WHERE p.child = n.id), ''::bytea) \
                                   <> t.parents \
                             LIMIT 1"
                        ),
                        &params,
                    )
                    .await
                    .map_err(pg)?;
                if let Some(row) = liar {
                    let id = ObjectId::from_slice(row.get::<_, &[u8]>(0))
                        .ok_or_else(|| crate::error::internal("a node id is not 32 bytes"))?;
                    let db_user: String = row.get(1);
                    return Err(Error::corrupt(
                        &id,
                        format_args!(
                            "its query rows do not match its content (written by database role '{db_user}')"
                        ),
                    ));
                }
            }
        }

        tx.commit().await.map_err(pg)?;
        Ok(report)
    }

    /// Fetches objects and returns their decompressed bytes with their stored kind.
    /// The bytes are NOT yet verified against the ids; callers verify through the core
    /// read functions, which hash everything they use.
    async fn fetch_raw(&self, ids: &[ObjectId]) -> Result<HashMap<ObjectId, (i16, Vec<u8>)>> {
        let client = self.client().await?;
        let mut out = HashMap::new();
        for batch in ids.chunks(BATCH_ROWS) {
            let keys: Vec<&[u8]> = batch.iter().map(|id| id.as_bytes().as_slice()).collect();
            let rows = client
                .query(
                    "SELECT id::bytea, kind, codec, raw_size, data FROM jennydb.objects \
                     WHERE id = ANY($1::bytea[])",
                    &[&keys],
                )
                .await
                .map_err(|e| from_pg(&e))?;
            for row in rows {
                let Some(id) = ObjectId::from_slice(row.get::<_, &[u8]>(0)) else {
                    continue;
                };
                let (kind, codec, raw_size): (i16, i16, i32) = (row.get(1), row.get(2), row.get(3));
                let codec = Codec::from_number(codec)
                    .ok_or_else(|| Error::corrupt(&id, format_args!("unknown codec {codec}")))?;
                let object_type = ObjectType::from_tag(kind as u8).ok_or_else(|| {
                    Error::corrupt(&id, format_args!("unknown object kind {kind}"))
                })?;
                let raw_size = usize::try_from(raw_size).unwrap_or(0);
                if jennydb_core::compress::max_raw_size(object_type)
                    .is_some_and(|max| raw_size > max)
                {
                    return Err(Error::corrupt(
                        &id,
                        "its stored size is too large for its kind",
                    ));
                }
                let raw = decompress(&id, codec, row.get::<_, &[u8]>(4), raw_size)?;
                out.insert(id, (kind, raw));
            }
        }
        Ok(out)
    }

    /// Reads and verifies one Node. `NODE_NOT_FOUND` if there is no such Node.
    pub async fn read_node(&self, id: &ObjectId) -> Result<Node> {
        let fetched = self.fetch_raw(std::slice::from_ref(id)).await?;
        let Some((kind, body)) = fetched.get(id) else {
            return Err(node_not_found(&id.to_hex()));
        };
        if *kind != ObjectType::Node.tag() as i16 {
            return Err(node_not_found(&id.to_hex()));
        }
        jennydb_core::content::verify_object(id, ObjectType::Node, body)?;
        Node::decode(body)
    }

    /// Reads the content of a Node: the bytes the writer passed, or for split JSON the
    /// JCS form with its strings restored. `None` if the Node has no content. Every
    /// object used is verified against its id.
    ///
    /// `max_bytes` bounds the content that will be assembled. Deduplicated storage can
    /// describe very large content with very little data, so the size is checked from
    /// the manifests before the data is fetched.
    pub async fn read_node_content(
        &self,
        id: &ObjectId,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>> {
        let node = self.read_node(id).await?;
        let Some(payload) = &node.payload else {
            return Ok(None);
        };
        let too_large = |size: u64| {
            Error::invalid_argument(
                "max_bytes",
                format_args!("the content is {size} bytes, more than the limit of {max_bytes}"),
            )
        };
        let missing = |id: &ObjectId| Error::corrupt(id, "an object it refers to is not stored");
        let mut have: HashMap<ObjectId, Vec<u8>> = HashMap::new();

        // Loads the content behind a reference into `have`, counting its full size
        // against the budget before fetching chunk data.
        let mut pending: Vec<ContentRef> = vec![payload.content];
        let mut split_checked = payload.encoding != PayloadEncoding::JsonSplit;
        while !pending.is_empty() {
            // Manifests and single chunks first.
            let ids: Vec<ObjectId> = pending
                .iter()
                .map(|r| r.id)
                .filter(|id| !have.contains_key(id))
                .collect();
            for (id, (_, raw)) in self.fetch_raw(&ids).await? {
                have.insert(id, raw);
            }
            let mut chunk_ids = Vec::new();
            // Bytes this round will fetch, from the manifests alone.
            let mut budget_used: u64 = 0;
            for reference in &pending {
                let body = have
                    .get(&reference.id)
                    .ok_or_else(|| missing(&reference.id))?;
                match reference.tag {
                    ContentTag::Chunk => {
                        budget_used = budget_used.saturating_add(body.len() as u64)
                    }
                    ContentTag::Blob => {
                        jennydb_core::content::verify_object(
                            &reference.id,
                            ObjectType::Blob,
                            body,
                        )?;
                        let blob = Blob::decode(body)?;
                        budget_used = budget_used.saturating_add(blob.total_len);
                        chunk_ids.extend(blob.chunks);
                    }
                }
                if budget_used > max_bytes {
                    return Err(too_large(budget_used));
                }
            }
            chunk_ids.sort_unstable();
            chunk_ids.dedup();
            chunk_ids.retain(|id| !have.contains_key(id));
            for (id, (_, raw)) in self.fetch_raw(&chunk_ids).await? {
                have.insert(id, raw);
            }
            pending.clear();

            // For split JSON, the document itself says which strings it needs.
            if !split_checked {
                split_checked = true;
                let mut fetch =
                    |_: ObjectType, id: &ObjectId| have.get(id).cloned().ok_or_else(|| missing(id));
                let document = jennydb_core::content::read_content(&payload.content, &mut fetch)?;
                let refs = json_refs(id, &document)?;
                // Every use of a string comes back in the result, so count them all.
                let restored = (document.len() as u64).saturating_add(refs.restored_string_bytes);
                if restored > max_bytes {
                    return Err(too_large(restored));
                }
                pending = refs.refs;
            }
        }

        let mut fetch =
            |_: ObjectType, id: &ObjectId| have.get(id).cloned().ok_or_else(|| missing(id));
        read_payload(id, &node, &mut fetch)
    }
}
