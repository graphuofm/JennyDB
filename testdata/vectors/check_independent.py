"""Independent re-derivation of the JennyDB format vectors, as a review aid.

Uses Python libraries only (blake3, cbor2, unicodedata, json); nothing here calls the
Rust implementation. FastCDC cut points are not re-implemented: the recorded chunk
lengths are checked to partition the input, and Blob bodies are rebuilt from them.

    pip install blake3 cbor2
    python testdata/vectors/check_independent.py testdata/vectors
"""
import json, sys, unicodedata, glob, os
import blake3, cbor2

D = sys.argv[1]
def load(n): return json.load(open(os.path.join(D, n + ".json")))
def oid(tag, body): return blake3.blake3(bytes([tag, 1]) + body).hexdigest()
def nfc(s): return unicodedata.normalize("NFC", s)
def cb(m): return cbor2.dumps(m, canonical=True)
def H(h): return bytes.fromhex(h)
def data(d):
    if "utf8" in d: return d["utf8"].encode()
    if "hex" in d: return H(d["hex"])
    if "xof_seed" in d: return blake3.blake3(d["xof_seed"].encode()).digest(length=d["len"])
    if "repeat" in d: return data(d["repeat"]) * d["times"]
    if "concat" in d: return b"".join(data(x) for x in d["concat"])
def jcs(v):  # good enough for these inputs: no exotic numbers, BMP-only keys
    return json.dumps(v, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
ok = 0
def check(name, got, want):
    global ok
    if got != want:
        print("MISMATCH", name, "\n  got ", got, "\n  want", want); sys.exit(1)
    ok += 1

# chunks
for n in ["chunk_empty", "chunk_hello"]:
    v = load(n); check(n, oid(1, data(v["input"]["data"])), v["expected"]["id"])

# content: single chunk, and blob bodies rebuilt from the listed chunk ids
v = load("content_65536"); check("content_65536", oid(1, data(v["input"]["data"])), v["expected"]["ref"]["id"])
for n in ["content_65537", "blob_1mib"]:
    v = load(n); e = v["expected"]; raw = data(v["input"]["data"])
    chunks = e["objects"][:-1]; off = 0
    for c in chunks:  # the recorded cut points really partition the input
        check(n + " chunk", oid(1, raw[off:off + c["len"]]), c["id"]); off += c["len"]
    check(n + " total", off, len(raw))
    body = cb({0: len(raw), 1: [H(c["id"]) for c in chunks]})
    check(n + " blob body", body.hex(), e["objects"][-1]["body_hex"])
    check(n + " blob id", oid(2, body), e["ref"]["id"])

# commits
def commit(i):
    m = {0: [H(p) for p in i["parents"][:1]] + sorted(H(p) for p in i["parents"][1:])}
    if i.get("adds"): m[1] = sorted(set(H(x) for x in i["adds"]))
    if i.get("retracts"): m[2] = sorted(set(H(x) for x in i["retracts"]))
    if i.get("paths"):
        m[3] = [[p, (H(t) if t else None)] for p, t in sorted(((nfc(p), t) for p, t in i["paths"]), key=lambda x: x[0].encode())]
    m[4] = nfc(i["author"])
    if i.get("message"): m[5] = nfc(i["message"])
    m[6] = i["created_at"]; m[7] = i["generation"]
    if i.get("idempotency_key"): m[8] = nfc(i["idempotency_key"])
    return cb(m)
for n in ["commit_root", "commit_normal", "commit_merge", "commit_octopus", "commit_path_delete"]:
    v = load(n); body = commit(v["input"])
    check(n + " body", body.hex(), v["expected"]["body_hex"]); check(n + " id", oid(4, body), v["expected"]["id"])

# nodes
def nfc_json(v):
    if isinstance(v, str): return nfc(v)
    if isinstance(v, list): return [nfc_json(x) for x in v]
    if isinstance(v, dict): return {nfc(k): nfc_json(x) for k, x in v.items()}
    return v
def content_ref(raw, e):
    """[tag, id] for content; Blob ids are taken from the recorded objects (FastCDC is not re-implemented here)."""
    if len(raw) <= 65536: return [1, H(oid(1, raw))]
    blob = [o for o in e["objects"] if o["type"] == "blob"]
    assert len(blob) == 1; return [2, H(blob[0]["id"])]
def walk(v, e, moved):
    if isinstance(v, str) and len(v.encode()) > 1024:
        b = v.encode(); moved.append(b)
        return {"$jref": content_ref(b, e)[1].hex(), "$len": len(b)}
    if isinstance(v, list): return [walk(x, e, moved) for x in v]
    if isinstance(v, dict): return {k: walk(x, e, moved) for k, x in v.items()}
    return v
def node(i, e, expect_split):
    m = {0: i["kind"]}
    if "content" in i:
        raw = data(i["content"]); ct = i.get("content_type")
        if expect_split:
            doc = json.loads(raw)
            doc = walk(doc, e, [])
            # numbers: python prints 1.5, 100.0 -> JCS wants 100; fix integral floats
            def fix(v):
                if isinstance(v, float) and v.is_integer(): return int(v)
                if isinstance(v, list): return [fix(x) for x in v]
                if isinstance(v, dict): return {k: fix(x) for k, x in v.items()}
                return v
            raw = jcs(fix(doc))
        m[1] = content_ref(raw, e)
        if ct and ct != "application/octet-stream": m[2] = ct
        if expect_split: m[3] = 1
    if "attrs" in i:
        a = nfc_json(json.loads(i["attrs"]))
        if a: m[4] = jcs(a).decode()
    if i.get("derived_from"):
        d = [H(x) for x in i["derived_from"]]
        m[5] = d if i.get("ordered") else sorted(set(d))
    if "canonical_key" in i: m[6] = H(i["canonical_key"])
    return cb(m)
for n, sp in [("node_minimal", False), ("node_full", True), ("node_plain_content", False), ("node_json_split", True),
              ("node_json_split_blob", True), ("node_json_content_type_parameters", True), ("node_json_not_split", False), ("node_nfc", False), ("node_ordered", False)]:
    v = load(n); body = node(v["input"], v["expected"], sp)
    check(n + " body", body.hex(), v["expected"]["body_hex"]); check(n + " id", oid(3, body), v["expected"]["id"])
print("all", ok, "independent checks passed")
