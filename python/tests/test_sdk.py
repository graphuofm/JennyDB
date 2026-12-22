"""Every public method of SPEC 7.1, against a real Postgres."""

import datetime
import json
import re
import threading

import pytest

import jennydb

HEX64 = re.compile(r"^[0-9a-f]{64}$")


def utc_now():
    return datetime.datetime.now(datetime.timezone.utc)


# ---- connect ---------------------------------------------------------------------------


def test_connect_needs_a_url():
    with pytest.raises(jennydb.ConnectionFailed) as raised:
        jennydb.connect()
    assert raised.value.code == "CONNECTION_FAILED"
    assert "JENNYDB_URL" in raised.value.hint


def test_connect_to_a_database_without_the_schema(empty_url):
    with pytest.raises(jennydb.NotInitialized) as raised:
        jennydb.connect(empty_url)
    assert "jennydb init" in raised.value.hint


def test_connect_to_nothing():
    with pytest.raises(jennydb.ConnectionFailed):
        jennydb.connect("postgresql://nobody@127.0.0.1:1/nothing?connect_timeout=2")
    with pytest.raises(jennydb.Error):
        jennydb.connect("this is not a connection string")


def test_connect_reads_the_environment(url, monkeypatch):
    monkeypatch.setenv("JENNYDB_URL", url)
    monkeypatch.setenv("JENNYDB_AGENT", "from-env")
    monkeypatch.setenv("JENNYDB_MODEL", "model-from-env")
    db = jennydb.connect()
    assert db.agent == "from-env"
    assert "from-env" in repr(db)
    # Arguments win over the environment.
    assert jennydb.connect(agent="explicit").agent == "explicit"
    # The model is recorded with what is written.
    br = db.branch(task="t")
    br.put("note", "x")
    assert br.commit().author == "from-env"


def test_connect_without_an_agent_name(url):
    one, two = jennydb.connect(url), jennydb.connect(url)
    assert re.fullmatch(r"agent-[0-9a-f]{6}", one.agent)
    assert one.agent != two.agent


# ---- branches --------------------------------------------------------------------------


def test_branch_names(db):
    today = utc_now().strftime("%Y%m%d")
    assert db.branch().name in (f"agents/a17/{today}", f"agents/a17/{utc_now():%Y%m%d}")
    assert db.branch(task="lemma-42").name == "agents/a17/lemma-42"
    assert db.branch(task="lemma 42 / part 2").name == "agents/a17/lemma-42-part-2"
    assert db.branch("scratch/one").name == "scratch/one"
    with pytest.raises(jennydb.InvalidArgument):
        db.branch(task="???")
    with pytest.raises(jennydb.InvalidArgument):
        db.branch("not a name")
    with pytest.raises(jennydb.RefNotFound):
        db.branch("x", from_="nowhere")


def test_branch_returns_the_existing_one(db):
    first = db.branch(task="t")
    first.put("note", "kept")
    commit = first.commit()
    again = db.branch(task="t")
    assert again.name == first.name
    assert again.head() == commit


def test_branch_from_and_ttl(db):
    base = db.branch("base")
    base.put("note", "on base")
    base.commit()
    child = db.branch("child", from_="base", ttl_days=3)
    assert [n.preview for n in child.nodes().items] == ["on base"]
    info = {r.name: r for r in db.branches().items}
    remaining = info["child"].expires_at - utc_now()
    assert datetime.timedelta(days=2, hours=23) < remaining <= datetime.timedelta(days=3)
    forever = db.branch("forever", ttl_days=None)
    assert {r.name: r for r in db.branches().items}[forever.name].expires_at is None
    # From a commit id.
    pinned = db.branch("pinned", from_=base.head().id)
    assert pinned.head() == base.head()


def test_checkout(db):
    db.branch("exists")
    assert db.checkout("exists").name == "exists"
    assert db.checkout("main").name == "main"
    with pytest.raises(jennydb.RefNotFound) as raised:
        db.checkout("missing")
    assert raised.value.hint


def test_branches(db):
    for name in ("agents/a17/one", "agents/a17/two", "agents/b/three"):
        db.branch(name)
    everything = db.branches()
    assert [r.name for r in everything.items] == ["agents/a17/one", "agents/a17/two", "agents/b/three", "main"]
    assert everything.next_cursor is None
    main = everything.items[-1]
    assert isinstance(main, jennydb.RefInfo)
    assert (main.kind, main.protected) == ("branch", True)
    assert HEX64.match(main.commit_id)
    assert main.updated_at.tzinfo is not None and main.owner
    assert [r.name for r in db.branches("agents/a17/").items] == ["agents/a17/one", "agents/a17/two"]
    page = db.branches(limit=2)
    assert len(page.items) == 2 and page.next_cursor
    rest = db.branches(limit=2, cursor=page.next_cursor)
    assert [r.name for r in rest.items] == ["agents/b/three", "main"]


# ---- writing ---------------------------------------------------------------------------


def test_put_buffers_until_commit(db):
    br = db.branch(task="t")
    ref = br.put("lemma", "n + 0 = n")
    assert isinstance(ref, jennydb.NodeRef)
    assert HEX64.match(ref.id) and ref.short_id == ref.id[:12]
    assert br.nodes().items == [], "nothing is visible before commit"
    with pytest.raises(jennydb.NodeNotFound):
        db.get(ref)
    commit = br.commit("first")
    assert isinstance(commit, jennydb.CommitInfo)
    assert (commit.author, commit.message, commit.generation) == ("a17", "first", 1)
    assert len(commit.parents) == 1 and commit.short_id == commit.id[:12]
    assert abs(commit.created_at - utc_now()) < datetime.timedelta(minutes=5)
    assert [n.id for n in br.nodes().items] == [ref.id]
    assert br.head() == commit


def test_put_content_types(db):
    br = db.branch(task="t")
    text = br.put("note", "héllo")
    data = br.put("blob", b"\x00\xff\x01")
    obj = br.put("result", {"b": [1, 2.5, None], "a": "x"})
    arr = br.put("result", [1, "two", {"three": 3}])
    empty = br.put("marker")
    typed = br.put("doc", "# title", content_type="text/markdown")
    raw_json = br.put("result", b'{"k": 1}', content_type="application/json")
    br.commit()

    assert db.read(text) == "héllo"
    assert db.read(data) == b"\x00\xff\x01"
    assert db.read(obj) == {"a": "x", "b": [1, 2.5, None]}
    assert db.read(arr) == [1, "two", {"three": 3}]
    assert db.read(empty) is None
    assert db.read(typed) == "# title"
    assert db.read(raw_json) == {"k": 1}

    assert db.get(text).content_type == "text/plain"
    assert db.get(obj).content_type == "application/json"
    assert db.get(typed).content_type == "text/markdown"
    assert db.get(empty).size is None
    assert db.get(text).size == len("héllo".encode())

    for bad in (42, 1.5, object(), {"x": float("nan")}, {"x": object()}):
        with pytest.raises(jennydb.InvalidArgument):
            br.put("note", bad)


def test_put_validates(db):
    br = db.branch(task="t")
    with pytest.raises(jennydb.InvalidArgument):
        br.put("Not A Kind", "x")
    with pytest.raises(jennydb.InvalidArgument):
        br.put("note", content_type="text/plain")  # a content type needs content
    with pytest.raises(jennydb.InvalidAttrs):
        br.put("note", "x", attrs=["not", "a", "dict"])
    with pytest.raises(jennydb.InvalidAttrs):
        br.put("note", "x", attrs={"n": 12345678901234567890123})
    with pytest.raises(jennydb.InvalidArgument):
        br.put("note", "x", derived_from=[42])
    with pytest.raises(jennydb.InvalidArgument):
        br.put("note", "x", derived_from=["zz"])
    with pytest.raises(jennydb.NodeNotFound):
        br.put("note", "x", derived_from=["0123456789ab"])
    with pytest.raises(jennydb.InvalidArgument):
        br.put("note", "x", canonical_key="short")
    assert br.nodes().items == [] and br.commit().generation == 1


def test_put_attrs_and_sources(db):
    br = db.branch(task="t")
    a = br.put("lemma", "a", attrs={"verified": True, "score": 0.5, "tags": ["x"]})
    b = br.put("lemma", "b")
    # A source can be a NodeRef from this same uncommitted batch.
    c = br.put("lemma", "c", derived_from=[b, a, b])
    br.commit()
    node_a = db.get(a)
    assert node_a.attrs == {"verified": True, "score": 0.5, "tags": ["x"]}
    assert db.get(c).derived_from == sorted([a.id, b.id]), "sorted and de-duplicated"
    # A source can also be a Node, an id string, or a prefix of at least 8 digits.
    d = br.put("lemma", "d", derived_from=[node_a, b.id, c.id[:10]])
    ordered = br.put("step", "e", derived_from=[c, a, c], ordered=True)
    br.commit()
    assert db.get(d).derived_from == sorted([a.id, b.id, c.id])
    assert db.get(ordered).derived_from == [c.id, a.id, c.id]
    # canonical_key makes two nodes that differ only in it different facts.
    keyed = br.put("lemma", "a", canonical_key="ab" * 32)
    br.commit()
    assert keyed.id != a.id
    assert db.get(keyed).canonical_key == "ab" * 32


def test_identical_content_is_stored_once(db):
    br = db.branch(task="t")
    big = "0123456789abcdef" * 20_000
    first = br.put("doc", big)
    br.commit()
    before = db.stats()
    other = db.branch(task="u")
    second = other.put("doc", big)
    other.commit()
    after = db.stats()
    assert first.id == second.id
    assert after.stored_bytes - before.stored_bytes < 1000, "only the commit is new"
    assert after.produced_bytes - before.produced_bytes == len(big)


def test_split_json_can_be_turned_off(db):
    br = db.branch(task="t")
    document = {"log": "x" * 5000, "n": 1}
    split = br.put("call", document)
    whole = br.put("call", document, split_json=False)
    br.commit()
    assert split.id != whole.id
    assert db.read(split) == document and db.read(whole) == document


def test_commit_is_safe_to_retry(db):
    br = db.branch(task="t")
    br.put("note", "once")
    first = br.commit("m", idempotency_key="step-1")
    br.put("note", "once")
    again = br.commit("m", idempotency_key="step-1")
    assert again == first
    assert len(db.log(br.name)) == 2, "the root commit and one commit"


def test_failed_commit_keeps_the_buffer(db):
    br = db.checkout("main")
    br.put("note", "not allowed here")
    with pytest.raises(jennydb.RefProtected) as raised:
        br.commit()
    assert "jennydb_merge" in raised.value.hint
    # The same buffered node can still go somewhere it is allowed.
    assert len(br._buffer) == 1
    br.discard()
    assert len(br._buffer) == 0


def test_retract(db):
    br = db.branch(task="t")
    keep, wrong = br.put("note", "right"), br.put("note", "wrong")
    br.commit()
    br.retract(wrong)
    commit = br.commit("withdraw")
    assert [n.id for n in br.nodes().items] == [keep.id]
    assert db.get(wrong).preview == "wrong", "history is kept"
    assert db.log(br.name)[0] == commit
    br.retract(keep.id[:12])
    br.commit()
    assert br.nodes().items == []


def test_paths(db):
    br = db.branch(task="t")
    v1, v2 = br.put("plan", "first plan"), br.put("plan", "second plan")
    assert br.get_path("plan/current") is None
    br.set_path("plan/current", v1)
    br.commit()
    found = br.get_path("plan/current")
    assert isinstance(found, jennydb.Node) and found.id == v1.id
    br.set_path("plan/current", v2.id)
    br.commit()
    assert br.get_path("plan/current").id == v2.id
    br.set_path("plan/current", None)
    br.commit()
    assert br.get_path("plan/current") is None
    br.set_path("/bad/", v1)
    with pytest.raises(jennydb.InvalidPath):
        br.commit()
    br.discard()


def test_discard(db):
    br = db.branch(task="t")
    kept = br.put("note", "kept")
    br.commit()
    br.put("note", "dropped")
    br.retract(kept)
    br.set_path("p", kept)
    br.discard()
    br.commit("nothing to add")
    assert [n.id for n in br.nodes().items] == [kept.id]
    assert br.get_path("p") is None


def test_nodes(db):
    br = db.branch(task="t")
    refs = []
    for i in range(5):
        refs.append(br.put("lemma" if i % 2 == 0 else "note", f"fact {i}", attrs={"i": i, "even": i % 2 == 0}))
        br.commit()
    newest_first = [n.preview for n in br.nodes().items]
    assert newest_first == [f"fact {i}" for i in (4, 3, 2, 1, 0)]
    assert [n.preview for n in br.nodes(kind="note").items] == ["fact 3", "fact 1"]
    assert [n.preview for n in br.nodes(where={"even": True}).items] == ["fact 4", "fact 2", "fact 0"]
    assert [n.preview for n in br.nodes(kind="lemma", where={"i": 2}).items] == ["fact 2"]
    page = br.nodes(limit=2)
    assert isinstance(page, jennydb.Page) and len(page.items) == 2 and page.next_cursor
    seen = [n.preview for n in page.items]
    while page.next_cursor:
        page = br.nodes(limit=2, cursor=page.next_cursor)
        seen += [n.preview for n in page.items]
    assert seen == newest_first
    node = br.nodes(limit=1).items[0]
    assert (node.kind, node.attrs, node.content) == ("lemma", {"i": 4, "even": True}, None)
    assert abs(node.created_at - utc_now()) < datetime.timedelta(minutes=5)


def test_delete(db):
    br = db.branch(task="gone")
    br.put("note", "x")
    br.delete()
    with pytest.raises(jennydb.RefNotFound):
        db.checkout(br.name)
    with pytest.raises(jennydb.RefProtected):
        db.checkout("main").delete()


# ---- reading ---------------------------------------------------------------------------


def test_get_and_read(db):
    br = db.branch(task="t")
    long_text = "".join(str(i % 10) for i in range(3000))
    ref = br.put("doc", long_text, attrs={"k": "v"})
    br.commit()
    node = db.get(ref)
    assert isinstance(node, jennydb.Node)
    assert node.preview == long_text[:500] and node.content is None
    assert (node.id, node.short_id, node.kind, node.size) == (ref.id, ref.short_id, "doc", 3000)
    full = db.get(ref.id[:9], full=True)
    assert full.content == long_text
    assert db.read(node) == long_text
    with pytest.raises(jennydb.NodeNotFound):
        db.read("0123456789abcdef")
    with pytest.raises(jennydb.InvalidArgument):
        db.get("xyz")


def test_log(db):
    br = db.branch(task="t")
    commits = []
    for i in range(3):
        br.put("note", f"n{i}")
        commits.append(br.commit(f"c{i}"))
    log = db.log(br.name)
    assert [c.message for c in log] == ["c2", "c1", "c0", None]
    assert log[:3] == commits[::-1]
    assert [c.message for c in db.log(br.name, limit=2)] == ["c2", "c1"]
    assert db.log(commits[0].id)[0] == commits[0]
    assert len(db.log()) == 1, "main has only the root commit"
    with pytest.raises(jennydb.RefNotFound):
        db.log("nowhere")


def test_diff(db):
    a, b = db.branch("a"), db.branch("b")
    only_a = a.put("note", "only a")
    plan_a = a.put("plan", "plan a")
    a.set_path("plan", plan_a)
    a.commit()
    only_b = b.put("note", "only b")
    b.commit()
    diff = db.diff("a", "b")
    assert isinstance(diff, jennydb.Diff)
    assert {r.id for r in diff.only_in_a} == {only_a.id, plan_a.id}
    assert [r.id for r in diff.only_in_b] == [only_b.id]
    assert all(isinstance(r, jennydb.NodeRef) for r in diff.only_in_a)
    assert diff.path_changes == [("plan", plan_a.id, None)]
    assert db.diff("a", "a") == jennydb.Diff([], [], [])


def test_derivation(db):
    br = db.branch(task="t")
    axiom = br.put("axiom", "0 is a number")
    lemma = br.put("lemma", "n + 0 = n", derived_from=[axiom])
    theorem = br.put("theorem", "addition commutes", derived_from=[lemma])
    br.commit()
    tree = db.derivation(theorem)
    assert [(n.id, level) for n, level in tree] == [(theorem.id, 0), (lemma.id, 1), (axiom.id, 2)]
    assert all(isinstance(n, jennydb.Node) for n, _ in tree)
    assert [level for _, level in db.derivation(theorem, depth=1)] == [0, 1]
    assert len(db.derivation(axiom)) == 1


def test_links_and_impact(db):
    br = db.branch(task="t")
    axiom = br.put("axiom", "0 is a number")
    lemma = br.put("lemma", "n + 0 = n", derived_from=[axiom])
    counter = br.put("fact", "a counterexample")
    # Ends may be put earlier in the same commit.
    link = br.link(counter, axiom, "contradicts", note="fails for n = 0")
    br.commit()
    assert db.get(link).kind == "link"
    assert db.get(link).derived_from == [counter.id, axiom.id]
    impact = db.impact(axiom, ref=br.name)
    assert impact.node.id == axiom.id
    assert impact.total == 2
    assert impact.authors == [db.agent]
    by_id = {i.node.id: i for i in impact.items}
    assert by_id[lemma.id].depth == 1 and by_id[lemma.id].link is None
    assert by_id[lemma.id].on_ref and by_id[lemma.id].authors == [db.agent]
    assert by_id[link.id].link == jennydb.Link("contradicts", counter.id, axiom.id)
    # main has none of it yet.
    assert not any(i.on_ref for i in db.impact(axiom).items)
    assert db.impact(lemma).total == 0
    assert len(db.impact(axiom, limit=1).items) == 1
    with pytest.raises(jennydb.InvalidArgument):
        br.link(axiom, axiom, "supports")
    with pytest.raises(jennydb.InvalidArgument):
        br.link(axiom, lemma, "Not A Word")


def test_stats(db):
    empty = db.stats()
    assert isinstance(empty, jennydb.Stats)
    assert (empty.nodes, empty.commits, empty.refs) == (0, 1, 1)
    br = db.branch(task="t")
    br.put("note", "x" * 100)
    br.commit()
    stats = db.stats()
    assert (stats.nodes, stats.commits, stats.refs) == (1, 2, 2)
    assert stats.produced_bytes == 100 and stats.stored_bytes > 0 and stats.objects >= 3
    assert stats.dedup_ratio is not None


# ---- merging ---------------------------------------------------------------------------


def test_merge_request_and_status(db):
    br = db.branch(task="t")
    br.put("note", "to be merged")
    br.commit()
    request = db.merge_request(br.name)
    assert isinstance(request, jennydb.MergeRequest)
    assert (request.source, request.target, request.status) == (br.name, "main", "queued")
    assert request.result_commit is None and request.error_code is None
    assert db.merge_status(request.id) == request
    other = db.branch("other")
    custom = db.merge_request(br.name, into="other", policy={"default": "theirs"})
    assert custom.target == other.name and custom.id != request.id
    with pytest.raises(jennydb.InvalidArgument):
        db.merge_request(br.name, policy={"default": "sideways"})
    with pytest.raises(jennydb.RefNotFound):
        db.merge_request("nowhere")
    with pytest.raises(jennydb.Error):
        db.merge_status(424242)


def test_merge(db):
    br = db.branch(task="t")
    ref = br.put("note", "merged")
    br.commit()
    head = db.merge(br.name, into="main")
    assert isinstance(head, jennydb.CommitInfo)
    assert db.checkout("main").head() == head
    assert [n.id for n in db.checkout("main").nodes().items] == [ref.id]
    # Merging again changes nothing.
    assert db.merge(br.name, into="main") == head


class OnlyVerified:
    name = "only-verified"

    def __init__(self):
        self.seen = []

    def check(self, nodes):
        self.seen.append(nodes)
        unverified = [n for n in nodes if not n.attrs.get("verified")]
        if unverified:
            return False, f"{unverified[0].short_id} is not verified"
        return True, "all verified"


def test_merge_gates(db):
    br = db.branch(task="t")
    good = br.put("lemma", "checked", attrs={"verified": True})
    br.commit()
    gate = OnlyVerified()
    db.merge(br.name, into="main", gates=[gate])
    assert [[n.id for n in nodes] for nodes in gate.seen] == [[good.id]]
    assert isinstance(gate.seen[0][0], jennydb.Node)

    bad = br.put("lemma", "unchecked")
    br.commit()
    with pytest.raises(jennydb.GateRejected) as raised:
        db.merge(br.name, into="main", gates=[OnlyVerified()])
    assert "only-verified" in raised.value.hint and "not verified" in raised.value.hint
    assert bad.id not in [n.id for n in db.checkout("main").nodes().items]

    class Broken:
        def check(self, nodes):
            raise RuntimeError("boom")

    with pytest.raises(jennydb.GateRejected) as raised:
        db.merge(br.name, into="main", gates=[Broken()])
    assert "Broken" in raised.value.hint and "boom" in raised.value.hint


def conflicting_branches(db):
    ours, theirs = db.branch("ours"), db.branch("theirs")
    mine = ours.put("plan", "our plan")
    ours.set_path("plan/current", mine)
    ours.commit()
    yours = theirs.put("plan", "their plan")
    theirs.set_path("plan/current", yours)
    theirs.commit()
    return mine, yours


def test_merge_policy(db):
    mine, yours = conflicting_branches(db)
    db.merge("theirs", into="ours", policy={"default": "fail", "paths": {"plan/": "theirs"}})
    assert db.checkout("ours").get_path("plan/current").id == yours.id
    assert db.conflicts(target="ours") == []


def test_conflicts_and_resolve(db):
    mine, yours = conflicting_branches(db)
    db.merge("theirs", into="ours")  # the default policy records a conflict
    assert db.checkout("ours").get_path("plan/current").id == mine.id
    (conflict,) = db.conflicts(target="ours")
    assert isinstance(conflict, jennydb.Conflict)
    assert (conflict.target, conflict.path, conflict.status) == ("ours", "plan/current", "open")
    assert (conflict.ours_node, conflict.theirs_node, conflict.base_node) == (mine.id, yours.id, None)
    assert db.conflicts() == [], "none on main"

    commit = db.resolve_conflict(conflict.id, yours)
    assert isinstance(commit, jennydb.CommitInfo)
    assert db.checkout("ours").get_path("plan/current").id == yours.id
    assert db.conflicts(target="ours") == []
    (resolved,) = db.conflicts(target="ours", status="resolved")
    assert resolved.id == conflict.id
    with pytest.raises(jennydb.InvalidArgument):
        db.conflicts(status="pending")


def test_resolve_conflict_by_deleting_the_path(db):
    conflicting_branches(db)
    db.merge("theirs", into="ours")
    (conflict,) = db.conflicts(target="ours")
    db.resolve_conflict(conflict.id, None)
    assert db.checkout("ours").get_path("plan/current") is None


# ---- coordination ----------------------------------------------------------------------


def test_claim_and_release(db, url):
    other = jennydb.connect(url, agent="b22")
    lease = db.claim("lemma-42")
    assert isinstance(lease, jennydb.Lease)
    assert (lease.key, lease.holder) == ("lemma-42", "a17")
    remaining = lease.expires_at - utc_now()
    assert datetime.timedelta(minutes=9) < remaining <= datetime.timedelta(minutes=10, seconds=5)
    assert other.claim("lemma-42") is None
    assert db.claim("lemma-42", ttl_seconds=30).expires_at < lease.expires_at, "claiming again renews"
    assert other.release("lemma-42") is None, "releasing what you do not hold does nothing"
    assert other.claim("lemma-42") is None
    assert db.release("lemma-42") is None
    assert other.claim("lemma-42").holder == "b22"
    with pytest.raises(jennydb.InvalidArgument):
        db.claim("x", ttl_seconds=0)


def test_lease(db, url):
    other = jennydb.connect(url, agent="b22")
    with db.lease("job", ttl_seconds=60) as lease:
        assert lease.holder == "a17"
        with pytest.raises(jennydb.LeaseHeld) as raised:
            with other.lease("job"):
                raise AssertionError("not reached")
        assert "a17" in raised.value.hint
    with other.lease("job") as lease:
        assert lease.holder == "b22"
    # Released even when the block fails.
    with pytest.raises(RuntimeError):
        with db.lease("job"):
            raise RuntimeError("work failed")
    assert other.claim("job") is not None


def test_kv(db):
    assert db.kv_get("config") is None
    assert db.kv_set("config", {"depth": 3, "tags": ["a"]}, expected_version=0) == 1
    assert db.kv_get("config") == ({"depth": 3, "tags": ["a"]}, 1)
    assert db.kv_set("config", [1, 2], expected_version=1) == 2
    assert db.kv_get("config") == ([1, 2], 2)
    with pytest.raises(jennydb.VersionMismatch) as raised:
        db.kv_set("config", "late", expected_version=1)
    assert "2" in raised.value.hint
    with pytest.raises(jennydb.VersionMismatch):
        db.kv_set("config", "new", expected_version=0)
    assert db.kv_set("config", None, expected_version=2) == 3
    assert db.kv_get("config") == (None, 3)
    for value in ("text", 7, 1.5, True):
        version = db.kv_get("scalar")[1] if db.kv_get("scalar") else 0
        db.kv_set("scalar", value, expected_version=version)
        assert db.kv_get("scalar")[0] == value
    with pytest.raises(jennydb.InvalidArgument):
        db.kv_set("config", object(), expected_version=3)


# ---- access (SPEC A.16, A.20) ----------------------------------------------------------


@pytest.fixture
def admin(server, database):
    """A member of jennydb_admin, which is not the schema owner."""
    role = server.create_role("IN ROLE jennydb_admin")
    return role, jennydb.connect(server.url(database, role), agent="boss")


@pytest.fixture
def member(server, database):
    """``(team, role, database)``: an ordinary agent role that is in a team's group role."""
    team = server.create_role("")
    role = server.create_role(f"IN ROLE jennydb_agent, {team}")
    return team, role, jennydb.connect(server.url(database, role), agent="b22")


def test_access_rules(admin, member):
    boss_role, boss = admin
    team, role, agent = member
    assert boss.access_rules() == []
    assert agent.allowed(role, "branch", "teams/b/x"), "no rule, no limit"

    rule = boss.grant_access(team, "branch", "teams/a/*", note="team A")
    assert (rule.role, rule.action, rule.pattern, rule.note) == (team, "branch", "teams/a/*", "team A")
    assert rule.granted_by == boss_role
    assert abs(utc_now() - rule.granted_at) < datetime.timedelta(minutes=5)
    assert rule.revoked_by is None and rule.revoked_at is None
    everyone = boss.grant_access("public", "branch", "runs/*")
    assert everyone.role == "public" and everyone.note is None
    assert agent.access_rules() == [rule, everyone], "everyone can read the rules"

    assert agent.allowed(role, "branch", "teams/a/x") is True
    assert agent.allowed(role, "branch", "teams/b/x") is False
    assert agent.allowed(boss_role, "branch", "teams/b/x"), "admins are not limited"
    assert agent.allowed(role, "merge", "main"), "merges have no rule"
    # The answer is what the database enforces.
    agent.branch("teams/a/x")
    with pytest.raises(jennydb.PermissionDenied) as raised:
        agent.branch("teams/b/x")
    assert "teams/a/*" in raised.value.hint

    revoked = boss.revoke_access(rule.id)
    assert (revoked.id, revoked.revoked_by) == (rule.id, boss_role)
    assert revoked.revoked_at is not None and revoked.revoked_at >= rule.granted_at
    assert boss.access_rules() == [everyone]
    assert boss.access_rules(include_revoked=True) == [revoked, everyone]
    assert not agent.allowed(role, "branch", "teams/a/x")
    with pytest.raises(jennydb.InvalidArgument):
        boss.revoke_access(rule.id)


def test_merge_rules(admin, member):
    _, boss = admin
    team, role, agent = member
    boss.grant_access(team, "merge", "teams/a/main")
    br = agent.branch(task="t")
    br.put("note", "x")
    br.commit()
    assert not agent.allowed(role, "merge", "main")
    with pytest.raises(jennydb.PermissionDenied) as raised:
        agent.merge_request(br.name)
    assert "teams/a/main" in raised.value.hint


def test_principals(admin, member):
    boss_role, boss = admin
    team, role, agent = member
    assert boss.principals() == []
    person = boss.set_principal(team, name="Team A")
    assert (person.kind, person.contact, person.responsible) == ("person", None, None)
    first = boss.set_principal(
        role, name="Literature agent", kind="agent", contact="lit@example.com", responsible=team
    )
    assert (first.role, first.name, first.kind) == (role, "Literature agent", "agent")
    assert (first.contact, first.responsible, first.updated_by) == ("lit@example.com", team, boss_role)
    assert abs(utc_now() - first.updated_at) < datetime.timedelta(minutes=5)
    assert agent.principals() == sorted([person, first], key=lambda p: p.role), "everyone can read them"

    # Describing a role again replaces all of it.
    second = boss.set_principal(role, name="Nightly job", kind="service")
    assert (second.name, second.kind, second.contact, second.responsible) == ("Nightly job", "service", None, None)

    assert boss.remove_principal(role) is True
    assert boss.remove_principal(role) is False
    assert boss.principals() == [person]


def test_only_admins_manage_access(db, member):
    team, role, agent = member
    rule = db.grant_access(team, "branch", "teams/a/*")  # the schema owner may
    known = db.set_principal(role, name="Literature agent", kind="agent")
    for refused in (
        lambda: agent.grant_access(role, "branch", "*"),
        lambda: agent.revoke_access(rule.id),
        lambda: agent.set_principal(role, name="The boss"),
        lambda: agent.remove_principal(role),
    ):
        with pytest.raises(jennydb.PermissionDenied) as raised:
            refused()
        assert raised.value.code == "PERMISSION_DENIED" and raised.value.hint
    assert db.access_rules(include_revoked=True) == [rule]
    assert db.principals() == [known]


def test_access_validates(db, member):
    team, role, _ = member
    for wrong in (
        lambda: db.grant_access("no_such_role_anywhere", "branch", "*"),
        lambda: db.grant_access(team, "delete", "*"),
        lambda: db.grant_access(team, "branch", "teams/*/x"),
        lambda: db.grant_access(team, "branch", "*", note=5),
        lambda: db.revoke_access(12345),
        lambda: db.revoke_access("1"),
        lambda: db.allowed(role, "delete", "main"),
        lambda: db.set_principal(role, name=" "),
        lambda: db.set_principal(role, name="x", kind="robot"),
    ):
        with pytest.raises(jennydb.InvalidArgument) as raised:
            wrong()
        assert raised.value.hint
    assert db.access_rules() == [] and db.principals() == []


# ---- errors, permissions, threads ------------------------------------------------------


def test_one_exception_class_per_error_code():
    codes = [
        "NOT_INITIALIZED", "CONNECTION_FAILED", "SCHEMA_MISMATCH", "PERMISSION_DENIED",
        "REF_PROTECTED", "REF_NOT_FOUND", "REF_EXISTS", "REF_CONFLICT", "NODE_NOT_FOUND",
        "COMMIT_NOT_FOUND", "AMBIGUOUS_ID", "INVALID_ARGUMENT", "INVALID_ATTRS", "INVALID_PATH",
        "PAYLOAD_TOO_LARGE", "LEASE_HELD", "VERSION_MISMATCH", "GATE_REJECTED", "MERGE_FAILED",
        "CORRUPT_OBJECT", "INTERNAL",
    ]  # fmt: skip
    for code in codes:
        name = "".join(part.capitalize() for part in code.split("_"))
        cls = getattr(jennydb, name)
        assert issubclass(cls, jennydb.Error) and cls.code == code
        assert name in jennydb.__all__
        error = cls("what happened.", "what to do.")
        assert (error.code, error.message, error.hint) == (code, "what happened.", "what to do.")
        assert str(error) == f"{code}: what happened. Hint: what to do."
    assert jennydb.RefConflict.__name__ == "RefConflict"
    assert jennydb.RefConflict.__module__ == "jennydb"


def test_errors_carry_code_message_hint(db):
    with pytest.raises(jennydb.Error) as raised:
        db.checkout("missing")
    error = raised.value
    assert type(error) is jennydb.RefNotFound
    assert error.code == "REF_NOT_FOUND" and "missing" in error.message and error.hint


def test_agents_stay_in_their_own_branches(db, agent_url):
    mine = db.branch("agents/a17/private")
    mine.put("note", "mine")
    mine.commit()
    agent = jennydb.connect(agent_url, agent="b22")

    theirs = agent.checkout("agents/a17/private")
    assert [n.preview for n in theirs.nodes().items] == ["mine"], "reading is allowed"
    theirs.put("note", "intruder")
    with pytest.raises(jennydb.PermissionDenied) as raised:
        theirs.commit()
    assert "jennydb_branch" in raised.value.hint
    with pytest.raises(jennydb.PermissionDenied):
        theirs.delete()
    with pytest.raises(jennydb.RefExists):
        agent.branch("agents/a17/private")

    main = agent.checkout("main")
    main.put("note", "straight to main")
    with pytest.raises(jennydb.RefProtected):
        main.commit()
    with pytest.raises(jennydb.RefProtected):
        agent.merge("agents/a17/private", into="main")

    own = agent.branch(task="t")
    own.put("note", "b22 works here", derived_from=[db.checkout("agents/a17/private").nodes().items[0]])
    own.commit()
    assert agent.merge_request(own.name).status == "queued"
    own.delete()


def test_a_database_is_shared_by_threads(db):
    errors, ids = [], {}

    def work(i):
        try:
            br = db.branch(task=f"thread-{i}")
            refs = []
            for j in range(5):
                refs.append(br.put("note", f"thread {i} fact {j}", attrs={"i": i}))
                br.commit()
            ids[i] = [r.id for r in refs]
            assert db.claim(f"task-{i}") is not None
        except Exception as e:  # noqa: BLE001
            errors.append(e)

    threads = [threading.Thread(target=work, args=(i,)) for i in range(12)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=120)
    assert errors == []
    for i in range(12):
        visible = [n.id for n in db.checkout(f"agents/a17/thread-{i}").nodes().items]
        assert visible == ids[i][::-1]
    assert db.stats().nodes == 60


def test_the_readme_example(db, url, monkeypatch):
    monkeypatch.setenv("JENNYDB_URL", url)
    monkeypatch.setenv("JENNYDB_AGENT", "me")
    lean_source, stmt = "theorem add_zero (n : Nat) : n + 0 = n := rfl", "n + 0 = n"
    setup = db.branch("setup")
    lemma_a, lemma_b = setup.put("lemma", "a"), setup.put("lemma", "b")
    setup.commit()

    db2 = jennydb.connect()
    br = db2.branch(task="lemma-42")
    assert br.name == "agents/me/lemma-42"
    if db2.claim("subgoal/lemma-42"):
        n = br.put("lemma", lean_source, attrs={"statement": stmt, "verified": True}, derived_from=[lemma_a, lemma_b])
        br.commit("prove lemma-42 by induction")
        request = db2.merge_request(br.name, into="main")
    assert request.status == "queued"
    assert db2.get(n).derived_from == sorted([lemma_a.id, lemma_b.id])
    assert db2.stats().dedup_ratio is not None
    assert json.dumps(db2.read(n)) == json.dumps(lean_source)


# ---- found by review -------------------------------------------------------------------


def test_an_idempotency_key_is_for_one_commit(db):
    br = db.branch(task="t")
    br.put("note", "first")
    first = br.commit("m", idempotency_key="k")
    # The key with other content is a mistake: nothing is reported as saved, and the
    # buffer is kept so the work is not lost.
    other = br.put("note", "second")
    with pytest.raises(jennydb.InvalidArgument) as raised:
        br.commit("m", idempotency_key="k")
    assert "idempotency_key" in raised.value.hint
    assert len(br._buffer) == 1
    assert br.head() == first
    second = br.commit("m", idempotency_key="k2")
    assert [n.id for n in br.nodes(limit=1).items] == [other.id]
    assert second.parents == [first.id]
    # And for one branch.
    elsewhere = db.branch(task="u")
    elsewhere.put("note", "first")
    with pytest.raises(jennydb.InvalidArgument):
        elsewhere.commit("m", idempotency_key="k")


def test_a_lease_block_is_exclusive_within_one_database(db, url):
    other = jennydb.connect(url, agent="b22")
    with db.lease("job"):
        with pytest.raises(jennydb.LeaseHeld):
            with db.lease("job"):
                raise AssertionError("not reached")
        # The failed inner block did not give the lease away.
        assert other.claim("job") is None
        entered = []

        def second_thread():
            try:
                with db.lease("job"):
                    entered.append("entered")
            except jennydb.LeaseHeld:
                entered.append("refused")

        thread = threading.Thread(target=second_thread)
        thread.start()
        thread.join(timeout=30)
        assert entered == ["refused"]
        with db.lease("another job"):
            pass
    with db.lease("job"):
        pass


def test_wrong_arguments_are_jennydb_errors(db):
    br = db.branch(task="t")
    with pytest.raises(jennydb.InvalidArgument):
        br.nodes(limit=-1)
    with pytest.raises(jennydb.InvalidArgument):
        db.log(limit=-5)
    with pytest.raises(jennydb.InvalidArgument):
        db.log(limit="many")
    with pytest.raises(jennydb.InvalidArgument):
        db.claim("k", ttl_seconds=-1)
    with pytest.raises(jennydb.InvalidArgument):
        br.put("note", "lone surrogate \ud800")
    with pytest.raises(jennydb.InvalidArgument):
        br.put("note", {"text": "lone surrogate \ud800"})
    with pytest.raises(jennydb.InvalidArgument):
        br.put("note", "x", attrs={"k": "\ud800"})
    with pytest.raises(jennydb.InvalidArgument):
        db.checkout("bad\ud800name")
    with pytest.raises(jennydb.InvalidArgument):
        db.log("ma\x00in")
    assert len(br._buffer) == 0


def test_a_database_is_not_used_after_fork(db):
    import os

    if not hasattr(os, "fork"):
        pytest.skip("no fork on this platform")
    br = db.branch(task="t")
    pid = os.fork()
    if pid == 0:
        # The child: every call must fail at once instead of hanging.
        code = 1
        try:
            try:
                db.log()
            except jennydb.ConnectionFailed as e:
                code = 0 if "jennydb.connect()" in e.hint else 2
            try:
                br.head()
                code = 3
            except jennydb.ConnectionFailed:
                pass
        finally:
            os._exit(code)
    _, status = os.waitpid(pid, 0)
    assert os.WEXITSTATUS(status) == 0
    assert db.log(), "the parent is unaffected"


def test_times_outside_what_datetime_can_hold():
    from jennydb import _time

    assert _time(None) is None
    assert _time(0).year == 1970
    assert _time(8_640_000_000_000_000).year == 9999  # the latest time the format allows
    assert _time(-(10**18)).year == 1
