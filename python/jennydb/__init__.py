"""JennyDB: git-style versioned memory for AI agents, inside your existing Postgres.

    import jennydb

    db = jennydb.connect()                      # reads JENNYDB_URL
    br = db.branch(task="lemma-42")             # agents/<you>/lemma-42, from main

    if db.claim("subgoal/lemma-42"):
        n = br.put("lemma", source, attrs={"statement": stmt}, derived_from=[a, b])
        br.commit("prove lemma-42 by induction")
        db.merge_request(br.name, into="main")

Every error is a subclass of :class:`jennydb.Error` with ``code``, ``message`` and
``hint``. All ids are 64 hexadecimal digits; where an id is taken, a prefix of at least
8 digits, a :class:`NodeRef` or a :class:`Node` is accepted too.
"""

from __future__ import annotations

import contextlib
import dataclasses
import datetime
import json
import os
import secrets
import threading
from typing import (
    Any,
    Dict,
    Generic,
    Iterable,
    Iterator,
    List,
    Optional,
    Protocol,
    Sequence,
    Tuple,
    TypeVar,
    Union,
)

from . import _errors, _native
from ._errors import (  # noqa: F401  (re-exported)
    AmbiguousId,
    CommitNotFound,
    ConnectionFailed,
    CorruptObject,
    Error,
    GateRejected,
    Internal,
    InvalidArgument,
    InvalidAttrs,
    InvalidPath,
    LeaseHeld,
    MergeFailed,
    NodeNotFound,
    NotInitialized,
    PayloadTooLarge,
    PermissionDenied,
    RefConflict,
    RefExists,
    RefNotFound,
    RefProtected,
    SchemaMismatch,
    VersionMismatch,
)
from ._native import FORMAT_VERSION, __version__

T = TypeVar("T")

# ----------------------------------------------------------------------------------------
# Data types (SPEC 7.2). All immutable.
# ----------------------------------------------------------------------------------------


@dataclasses.dataclass(frozen=True)
class NodeRef:
    """The id of a node."""

    id: str
    short_id: str


@dataclasses.dataclass(frozen=True)
class Node:
    """A fact: its metadata, a preview of its content and, when asked for, the content."""

    id: str
    short_id: str
    kind: str
    content_type: str
    size: Optional[int]
    attrs: Dict[str, Any]
    derived_from: List[str]
    canonical_key: Optional[str]
    #: The first 500 characters of the content, if it is text.
    preview: Optional[str]
    created_at: datetime.datetime
    #: The whole content, decoded like :meth:`Database.read`. Only set by
    #: ``Database.get(..., full=True)``.
    content: Union[bytes, str, dict, list, None] = None


@dataclasses.dataclass(frozen=True)
class Link:
    """A link between two nodes: ``from_`` relates to ``to`` by ``relation``."""

    relation: str
    from_: str
    to: str


@dataclasses.dataclass(frozen=True)
class ImpactItem:
    """A node that depends on the one asked about, found by :meth:`Database.impact`."""

    node: Node
    #: 1 for a node derived from it directly, 2 for one derived from that, ...
    depth: int
    #: Whether the ref asked about shows this node.
    on_ref: bool
    #: Set when the node is a link.
    link: Optional[Link]
    #: The agents that wrote it.
    authors: List[str]
    #: Whether that ref shows it only as an old version, replaced on its path.
    replaced: bool = False


@dataclasses.dataclass(frozen=True)
class Impact:
    node: Node
    authors: List[str]
    #: Nearest first, at most the limit asked for.
    items: List[ImpactItem]
    #: How many were found in all.
    total: int


@dataclasses.dataclass(frozen=True)
class CommitInfo:
    id: str
    short_id: str
    parents: List[str]
    author: str
    message: Optional[str]
    generation: int
    created_at: datetime.datetime


@dataclasses.dataclass(frozen=True)
class RefInfo:
    """A branch or a tag."""

    name: str
    commit_id: str
    kind: str
    protected: bool
    owner: str
    expires_at: Optional[datetime.datetime]
    updated_at: datetime.datetime


@dataclasses.dataclass(frozen=True)
class Diff:
    only_in_a: List[NodeRef]
    only_in_b: List[NodeRef]
    #: ``(path, node id on a or None, node id on b or None)``
    path_changes: List[Tuple[str, Optional[str], Optional[str]]]


@dataclasses.dataclass(frozen=True)
class MergeRequest:
    id: int
    source: str
    target: str
    #: ``queued``, ``running``, ``done`` or ``failed``
    status: str
    result_commit: Optional[str]
    error_code: Optional[str]
    error_detail: Optional[str]


@dataclasses.dataclass(frozen=True)
class Conflict:
    id: int
    target: str
    path: str
    base_node: Optional[str]
    ours_node: Optional[str]
    theirs_node: Optional[str]
    status: str


@dataclasses.dataclass(frozen=True)
class Lease:
    key: str
    holder: str
    expires_at: datetime.datetime


@dataclasses.dataclass(frozen=True)
class Stats:
    produced_bytes: int
    stored_bytes: int
    dedup_ratio: Optional[float]
    objects: int
    nodes: int
    commits: int
    refs: int


@dataclasses.dataclass(frozen=True)
class AccessRule:
    """Members of the database role ``role`` may do ``action`` on names ``pattern`` covers."""

    id: int
    #: A database role, or ``public`` for everyone.
    role: str
    #: ``branch`` (create branches) or ``merge`` (ask for merges into a target)
    action: str
    #: ``*``, a name, or a prefix like ``teams/a/*``
    pattern: str
    note: Optional[str]
    granted_by: str
    granted_at: datetime.datetime
    #: Set once the rule is revoked.
    revoked_by: Optional[str]
    revoked_at: Optional[datetime.datetime]


@dataclasses.dataclass(frozen=True)
class Principal:
    """Who a database role is."""

    role: str
    #: A name for people to read, like ``Nightly literature agent``.
    name: str
    #: ``person``, ``agent`` or ``service``
    kind: str
    contact: Optional[str]
    #: The role answerable for this one.
    responsible: Optional[str]
    updated_by: str
    updated_at: datetime.datetime


@dataclasses.dataclass(frozen=True)
class Page(Generic[T]):
    """One page of a list. Pass ``next_cursor`` as ``cursor`` to get the next one."""

    items: List[T]
    next_cursor: Optional[str]


class Gate(Protocol):
    """A check that the new nodes of a merge must pass (SPEC 7.3)."""

    def check(self, nodes: List[Node]) -> Tuple[bool, str]:
        """Returns ``(passed, reason)``."""
        ...


NodeId = Union[str, NodeRef, Node]
Content = Union[str, bytes, bytearray, memoryview, dict, list, None]

# ----------------------------------------------------------------------------------------
# Helpers
# ----------------------------------------------------------------------------------------


def _short(id: str) -> str:
    return id[:12]


def _time(ms: Optional[int]) -> Optional[datetime.datetime]:
    if ms is None:
        return None
    try:
        return datetime.datetime.fromtimestamp(ms / 1000.0, tz=datetime.timezone.utc)
    except (OverflowError, OSError, ValueError):
        # The format allows times that datetime cannot hold (after the year 9999).
        edge = datetime.datetime.max if ms > 0 else datetime.datetime.min
        return edge.replace(tzinfo=datetime.timezone.utc)


def _invalid(field: str, reason: str) -> Error:
    return InvalidArgument(f"Invalid argument '{field}': {reason}.", f"Field {field}: {reason}.")


def _id(value: Any, field: str = "node_id") -> str:
    if isinstance(value, (NodeRef, Node)):
        return value.id
    if isinstance(value, str):
        return value
    raise _invalid(field, "must be an id string, a NodeRef or a Node")


def _node_ref(id: str) -> NodeRef:
    return NodeRef(id=id, short_id=_short(id))


def _node(d: Dict[str, Any], content: Any = None) -> Node:
    return Node(
        id=d["id"],
        short_id=_short(d["id"]),
        kind=d["kind"],
        content_type=d["content_type"],
        size=d["size"],
        attrs=d["attrs"],
        derived_from=d["derived_from"],
        canonical_key=d["canonical_key"],
        preview=d["preview"],
        created_at=_time(d["created_at_ms"]),  # type: ignore[arg-type]
        content=content,
    )


def _commit(d: Dict[str, Any]) -> CommitInfo:
    return CommitInfo(
        id=d["id"],
        short_id=_short(d["id"]),
        parents=d["parents"],
        author=d["author"],
        message=d["message"],
        generation=d["generation"],
        created_at=_time(d["created_at_ms"]),  # type: ignore[arg-type]
    )


def _ref(d: Dict[str, Any]) -> RefInfo:
    return RefInfo(
        name=d["name"],
        commit_id=d["commit_id"],
        kind=d["kind"],
        protected=d["protected"],
        owner=d["owner"],
        expires_at=_time(d["expires_at_ms"]),
        updated_at=_time(d["updated_at_ms"]),  # type: ignore[arg-type]
    )


def _lease(d: Dict[str, Any]) -> Lease:
    return Lease(key=d["key"], holder=d["holder"], expires_at=_time(d["expires_at_ms"]))  # type: ignore[arg-type]


def _request(d: Dict[str, Any]) -> MergeRequest:
    return MergeRequest(**d)


def _rule(d: Dict[str, Any]) -> AccessRule:
    return AccessRule(
        id=d["id"],
        role=d["role"],
        action=d["action"],
        pattern=d["pattern"],
        note=d["note"],
        granted_by=d["granted_by"],
        granted_at=_time(d["granted_at_ms"]),  # type: ignore[arg-type]
        revoked_by=d["revoked_by"],
        revoked_at=_time(d["revoked_at_ms"]),
    )


def _principal(d: Dict[str, Any]) -> Principal:
    return Principal(
        role=d["role"],
        name=d["name"],
        kind=d["kind"],
        contact=d["contact"],
        responsible=d["responsible"],
        updated_by=d["updated_by"],
        updated_at=_time(d["updated_at_ms"]),  # type: ignore[arg-type]
    )


def _is_json(content_type: str) -> bool:
    return content_type.split(";")[0].strip(" \t").lower() == "application/json"


def _decode(content: Optional[bytes], content_type: str) -> Union[bytes, str, dict, list, None]:
    """Content as Python data: JSON parsed, text as str, anything else as bytes."""
    if content is None:
        return None
    if _is_json(content_type):
        try:
            return json.loads(content)
        except ValueError:
            return content
    if content_type.lower().startswith("text/"):
        try:
            return content.decode("utf-8")
        except UnicodeDecodeError:
            return content
    return content


def _encode(content: Content, content_type: Optional[str]) -> Tuple[Optional[bytes], Optional[str]]:
    """Content as bytes, with the content type that goes with its Python type."""
    if content is None:
        return None, content_type
    if isinstance(content, str):
        try:
            return content.encode("utf-8"), content_type or "text/plain"
        except UnicodeEncodeError:
            raise _invalid("content", "is not valid Unicode text") from None
    if isinstance(content, (bytes, bytearray, memoryview)):
        return bytes(content), content_type
    if isinstance(content, (dict, list)):
        try:
            text = json.dumps(content, ensure_ascii=False, allow_nan=False, separators=(",", ":"))
            data = text.encode("utf-8")
        except (TypeError, ValueError) as e:  # UnicodeEncodeError is a ValueError
            raise _invalid("content", f"cannot be written as JSON ({e})") from None
        return data, content_type or "application/json"
    raise _invalid("content", "must be str, bytes, dict or list")


def _json_arg(value: Any, field: str) -> Optional[str]:
    if value is None:
        return None
    try:
        return json.dumps(value, ensure_ascii=False, allow_nan=False)
    except (TypeError, ValueError) as e:
        raise _invalid(field, f"cannot be written as JSON ({e})") from None


def _segment(text: str) -> str:
    """``text`` reduced to what a branch name segment allows."""
    kept = "".join(c if (c.isascii() and (c.isalnum() or c in "._-")) else "-" for c in text.strip())
    while "--" in kept:
        kept = kept.replace("--", "-")
    return kept.strip("-")[:64]


class _Native:
    """The native database, with two checks around every call.

    - A ``Database`` does not survive ``fork``: its connections and threads belong to
      the process that made it, and a call in the child would wait forever.
    - An argument of the wrong type or range is the caller's mistake, and is reported
      like every other one.
    """

    def __init__(self, native: Any) -> None:
        self._native = native
        self._pid = os.getpid()
        #: Keys held through ``Database.lease`` by this object.
        self.leases: set = set()
        self.lock = threading.Lock()

    def __getattr__(self, name: str) -> Any:
        target = getattr(self._native, name)
        if not callable(target):
            return target

        def call(*args: Any) -> Any:
            if os.getpid() != self._pid:
                raise ConnectionFailed(
                    "This Database was opened in another process.",
                    "Call jennydb.connect() in each process; a Database cannot be used after fork.",
                )
            try:
                return target(*args)
            except (OverflowError, TypeError, UnicodeError) as e:
                raise _invalid("argument", str(e)) from None

        return call


class _GateAdapter:
    """What the native module calls for a :class:`Gate`."""

    def __init__(self, gate: Any) -> None:
        self._gate = gate
        self.name = str(getattr(gate, "name", type(gate).__name__))

    def check_json(self, nodes: str) -> str:
        passed, reason = self._gate.check([_node(d) for d in json.loads(nodes)])
        return json.dumps([bool(passed), str(reason)])


# ----------------------------------------------------------------------------------------
# Branch
# ----------------------------------------------------------------------------------------


class Branch:
    """A branch to write to. Writes are buffered and sent by :meth:`commit`.

    Not thread-safe: use one ``Branch`` object per thread (they can share a branch).
    """

    def __init__(self, native: Any, name: str) -> None:
        self._native = native
        self._buffer = _native.Buffer()
        self._retracts: List[str] = []
        self._paths: List[Tuple[str, Optional[str]]] = []
        self.name = name

    def __repr__(self) -> str:
        return f"Branch({self.name!r})"

    def put(
        self,
        kind: str,
        content: Content = None,
        *,
        content_type: Optional[str] = None,
        attrs: Optional[Dict[str, Any]] = None,
        derived_from: Optional[Iterable[NodeId]] = None,
        ordered: bool = False,
        canonical_key: Optional[str] = None,
        split_json: bool = True,
    ) -> NodeRef:
        """Adds a node to the next commit and returns its id.

        ``content`` can be ``str`` (stored as text), ``bytes``, or a ``dict`` or
        ``list`` (stored as JSON). ``derived_from`` lists the nodes this one is based
        on, which may include nodes put earlier on this branch and not yet committed.
        Nothing is sent to the database before :meth:`commit`.
        """
        if attrs is not None and not isinstance(attrs, dict):
            raise InvalidAttrs(
                "Invalid attrs: must be a dict.",
                "Store large or exact numbers as strings; keep attrs under 64 KiB.",
            )
        data, content_type = _encode(content, content_type)
        sources = [_id(source, "derived_from") for source in (derived_from or ())]
        id = self._native.put(
            self._buffer,
            kind,
            data,
            content_type,
            _json_arg(attrs, "attrs") if attrs else None,
            sources,
            bool(ordered),
            canonical_key,
            bool(split_json),
        )
        return _node_ref(id)

    def link(self, from_: NodeId, to: NodeId, relation: str, *, note: Optional[str] = None) -> NodeRef:
        """Adds a link to the next commit: ``from_`` relates to ``to`` by ``relation``,
        such as ``"supports"``, ``"contradicts"``, ``"supersedes"``, ``"refines"``,
        ``"duplicates"`` or ``"cites"``. A link is a node of kind ``link``: it can be
        retracted, merged and listed like any other."""
        id = self._native.link(self._buffer, _id(from_, "from_"), _id(to, "to"), relation, note)
        return _node_ref(id)

    def retract(self, node_id: NodeId) -> None:
        """Withdraws a node from this branch in the next commit. History is kept."""
        self._retracts.append(_id(node_id))

    def set_path(self, path: str, node_id: Optional[NodeId]) -> None:
        """Points a named path such as ``plan/current`` at a node in the next commit.
        ``None`` deletes the path."""
        self._paths.append((path, None if node_id is None else _id(node_id)))

    def commit(self, message: Optional[str] = None, *, idempotency_key: Optional[str] = None) -> CommitInfo:
        """Writes everything buffered as one commit.

        Safe to retry: content is stored once, and with ``idempotency_key`` the same
        commit made again returns the first result. A key belongs to one commit: with
        other content or on another branch it is refused. If the commit fails the
        buffer is kept.
        """
        retracts, paths = list(self._retracts), list(self._paths)
        result = self._native.commit(
            self.name,
            self._buffer,
            retracts,
            json.dumps(paths),
            message,
            idempotency_key,
        )
        # Only what was sent is forgotten.
        del self._retracts[: len(retracts)]
        del self._paths[: len(paths)]
        return _commit(json.loads(result))

    def discard(self) -> None:
        """Drops what has been buffered since the last commit."""
        self._buffer.clear()
        self._retracts.clear()
        self._paths.clear()

    def head(self) -> CommitInfo:
        """The newest commit of the branch."""
        return _commit(json.loads(self._native.head(self.name)))

    def nodes(
        self,
        *,
        kind: Optional[str] = None,
        where: Optional[Dict[str, Any]] = None,
        limit: int = 50,
        cursor: Optional[str] = None,
    ) -> "Page[Node]":
        """The nodes visible on the branch, newest first.

        ``where`` matches attrs by containment, like ``{"verified": True}``.
        """
        page = json.loads(self._native.nodes(self.name, kind, _json_arg(where, "where"), limit, cursor))
        return Page(items=[_node(d) for d in page["items"]], next_cursor=page["next_cursor"])

    def get_path(self, path: str) -> Optional[Node]:
        """The node a path points at, or ``None``."""
        found = json.loads(self._native.path(self.name, path))
        return None if found is None else _node(found)

    def delete(self) -> None:
        """Deletes the branch. Only your own, unprotected branches can be deleted."""
        self._native.delete_branch(self.name)
        self.discard()


# ----------------------------------------------------------------------------------------
# Database
# ----------------------------------------------------------------------------------------


class Database:
    """A connection pool to one JennyDB database. Thread-safe. Made by :func:`connect`."""

    def __init__(self, native: Any) -> None:
        self._native = native if isinstance(native, _Native) else _Native(native)

    def __repr__(self) -> str:
        return f"Database(agent={self.agent!r})"

    @property
    def agent(self) -> str:
        """The name recorded as the author of commits and in provenance."""
        return self._native.agent

    # ---- branches ----------------------------------------------------------------------

    def branch(
        self,
        name: Optional[str] = None,
        *,
        from_: str = "main",
        task: Optional[str] = None,
        ttl_days: Optional[int] = 7,
    ) -> Branch:
        """Your working branch, created from ``from_`` if it does not exist yet.

        Without ``name`` the branch is ``agents/<agent>/<task>``; ``task`` defaults to
        today's date (YYYYMMDD, UTC).
        """
        if name is None:
            if task is None:
                task = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%d")
            segment = _segment(str(task))
            if not segment:
                raise _invalid("task", "must contain letters or digits, like 'lemma-42'")
            name = f"agents/{_segment(self.agent) or 'agent'}/{segment}"
        created = json.loads(self._native.create_branch(name, from_, ttl_days))
        return Branch(self._native, created["ref"]["name"])

    def checkout(self, name: str) -> Branch:
        """Opens an existing branch. ``RefNotFound`` if there is none."""
        ref = json.loads(self._native.get_ref(name))
        if ref["kind"] != "branch":
            raise RefNotFound(
                f"'{name}' is a {ref['kind']}, not a branch.",
                "Create a branch from it with db.branch(name, from_=...).",
            )
        return Branch(self._native, ref["name"])

    def branches(
        self, prefix: Optional[str] = None, *, limit: int = 50, cursor: Optional[str] = None
    ) -> "Page[RefInfo]":
        """Branches and tags, by name."""
        page = json.loads(self._native.list_refs(prefix, limit, cursor))
        return Page(items=[_ref(d) for d in page["items"]], next_cursor=page["next_cursor"])

    # ---- reading -----------------------------------------------------------------------

    def get(self, node_id: NodeId, *, full: bool = False) -> Node:
        """A node's metadata with a 500 character preview; with ``full`` also its
        content, in ``Node.content``."""
        info = json.loads(self._native.node_info(_id(node_id)))
        content = None
        if full:
            content = _decode(self._native.read(info["id"]), info["content_type"])
        return _node(info, content)

    def read(self, node_id: NodeId) -> Union[bytes, str, dict, list, None]:
        """The content of a node, decoded by its content type: JSON as ``dict`` or
        ``list``, ``text/*`` as ``str``, anything else as ``bytes``. ``None`` if the
        node has no content."""
        info = json.loads(self._native.node_info(_id(node_id)))
        return _decode(self._native.read(info["id"]), info["content_type"])

    def log(self, ref: str = "main", *, limit: int = 20) -> List[CommitInfo]:
        """The newest commits of a branch, tag or commit id."""
        return [_commit(d) for d in json.loads(self._native.log(ref, limit))]

    def diff(self, a: str, b: str) -> Diff:
        """What is visible on one of two branches, tags or commits and not the other."""
        d = json.loads(self._native.diff(a, b))
        return Diff(
            only_in_a=[_node_ref(i) for i in d["only_in_a"]],
            only_in_b=[_node_ref(i) for i in d["only_in_b"]],
            path_changes=[(p, x, y) for p, x, y in d["path_changes"]],
        )

    def derivation(self, node_id: NodeId, *, depth: int = 5) -> List[Tuple[Node, int]]:
        """Where a node came from: ``(node, level)`` pairs, the node itself at level 0."""
        tree = json.loads(self._native.derivation(_id(node_id), depth))
        return [(_node(d), level) for d, level in tree]

    def impact(self, node_id: NodeId, *, ref: str = "main", depth: int = 5, limit: int = 100) -> Impact:
        """What depends on a node: every node derived from it, directly or not, and the
        links to and from it, on any branch, nearest first. ``on_ref`` says which ones
        ``ref`` shows, ``replaced`` which of those are old versions there."""
        d = json.loads(self._native.impact(_id(node_id), ref, depth, limit))

        def item(i: Dict[str, Any]) -> ImpactItem:
            link = i["link"]
            return ImpactItem(
                node=_node(i["node"]),
                depth=i["depth"],
                on_ref=i["on_ref"],
                link=None if link is None else Link(relation=link["relation"], from_=link["from"], to=link["to"]),
                authors=i["authors"],
                replaced=i["replaced"],
            )

        return Impact(node=_node(d["node"]), authors=d["authors"], items=[item(i) for i in d["items"]], total=d["total"])

    def stats(self) -> Stats:
        return Stats(**json.loads(self._native.stats()))

    # ---- merging -----------------------------------------------------------------------

    def merge_request(
        self, source: str, *, into: str = "main", policy: Optional[Dict[str, Any]] = None
    ) -> MergeRequest:
        """Asks for ``source`` to be merged; the merge worker does it. Follow it with
        :meth:`merge_status`."""
        return _request(json.loads(self._native.merge_request(source, into, _json_arg(policy, "policy"))))

    def merge_status(self, request_id: int) -> MergeRequest:
        return _request(json.loads(self._native.merge_status(request_id)))

    def merge(
        self,
        source: str,
        *,
        into: str,
        policy: Optional[Dict[str, Any]] = None,
        gates: Sequence[Gate] = (),
    ) -> CommitInfo:
        """Merges now and returns the commit ``into`` is at afterwards. A protected
        target needs the merger role."""
        adapters = [_GateAdapter(gate) for gate in gates]
        return _commit(json.loads(self._native.merge(source, into, _json_arg(policy, "policy"), adapters)))

    def conflicts(self, *, target: str = "main", status: str = "open") -> List[Conflict]:
        return [Conflict(**d) for d in json.loads(self._native.conflicts(target, status))]

    def resolve_conflict(self, conflict_id: int, node_id: Optional[NodeId]) -> CommitInfo:
        """Settles a conflict by choosing the node for its path; ``None`` deletes the path."""
        chosen = None if node_id is None else _id(node_id)
        return _commit(json.loads(self._native.resolve_conflict(conflict_id, chosen)))

    # ---- coordination ------------------------------------------------------------------

    def claim(self, key: str, *, ttl_seconds: int = 600) -> Optional[Lease]:
        """Claims a task key. ``None`` if someone else holds it. Claims expire."""
        lease = json.loads(self._native.claim(key, ttl_seconds))
        return None if lease is None else _lease(lease)

    @contextlib.contextmanager
    def lease(self, key: str, *, ttl_seconds: int = 600) -> Iterator[Lease]:
        """Holds a task key for a ``with`` block. ``LeaseHeld`` if someone else has it,
        or if this ``Database`` is already inside a ``with db.lease(key)`` for the same
        key (in this thread or another): the block is exclusive."""
        with self._native.lock:
            if key in self._native.leases:
                raise LeaseHeld(
                    f"Lease '{key}' is already held by this Database.",
                    f"Held by {self.agent} until its with block ends. Pick another task, or check back later.",
                )
            self._native.leases.add(key)
        try:
            lease = _lease(json.loads(self._native.claim_or_fail(key, ttl_seconds)))
            try:
                yield lease
            finally:
                self._native.release(key)
        finally:
            with self._native.lock:
                self._native.leases.discard(key)

    def release(self, key: str) -> None:
        """Gives a claim back. Does nothing if you do not hold it."""
        self._native.release(key)

    def kv_get(self, key: str) -> Optional[Tuple[Any, int]]:
        """``(value, version)``, or ``None`` if the key is not set."""
        found = json.loads(self._native.kv_get(key))
        return None if found is None else (found[0], found[1])

    def kv_set(self, key: str, value: Any, *, expected_version: int) -> int:
        """Writes a value if the key is still at ``expected_version`` (0: not set yet).
        Returns the new version; ``VersionMismatch`` if someone else wrote first."""
        text = _json_arg(value, "value")
        return self._native.kv_set(key, "null" if text is None else text, expected_version)

    # ---- access ------------------------------------------------------------------------

    def access_rules(self, *, include_revoked: bool = False) -> List[AccessRule]:
        """The access rules, oldest first. While an action has no active rule it is not
        limited."""
        return [_rule(d) for d in json.loads(self._native.access_rules(bool(include_revoked)))]

    def grant_access(self, role: str, action: str, pattern: str, *, note: Optional[str] = None) -> AccessRule:
        """Lets members of a database role create branches (``action="branch"``) or ask
        for merges into targets (``"merge"``) whose names ``pattern`` covers: ``*``, a
        name, or a prefix like ``teams/a/*``. ``role`` is often a team's group role;
        ``public`` is everyone. ``note`` says why, and is kept with the rule.

        Once an action has a rule, only its rules allow it. The schema owner and admins
        are not limited. Admins only: ``PermissionDenied`` for anyone else.
        """
        return _rule(json.loads(self._native.grant_access(role, action, pattern, note)))

    def revoke_access(self, rule_id: int) -> AccessRule:
        """Revokes a rule by its id and returns it. The rule is kept, marked with who
        revoked it and when. Revoking the last rule of an action lifts the limit on it.
        ``InvalidArgument`` if there is no such active rule. Admins only."""
        return _rule(json.loads(self._native.revoke_access(rule_id)))

    def allowed(self, role: str, action: str, name: str) -> bool:
        """Whether the access rules let ``role`` do ``action`` (``branch`` or ``merge``)
        on ``name``."""
        return self._native.allowed(role, action, name)

    def principals(self) -> List[Principal]:
        """Who the database roles are, by role; only those someone has described."""
        return [_principal(d) for d in json.loads(self._native.principals())]

    def set_principal(
        self,
        role: str,
        *,
        name: str,
        kind: str = "person",
        contact: Optional[str] = None,
        responsible: Optional[str] = None,
    ) -> Principal:
        """Says who a database role is, replacing everything said before: a ``name`` for
        people to read, a ``kind`` (``person``, ``agent`` or ``service``), a ``contact``
        and the ``responsible`` role, usually a person's. Admins only."""
        return _principal(json.loads(self._native.set_principal(role, name, kind, contact, responsible)))

    def remove_principal(self, role: str) -> bool:
        """Forgets who a role is. Returns whether anything was recorded. Admins only."""
        return self._native.remove_principal(role)


def connect(
    url: Optional[str] = None,
    *,
    agent: Optional[str] = None,
    model: Optional[str] = None,
    session: Optional[str] = None,
) -> Database:
    """Connects to a JennyDB database.

    ``url`` defaults to the environment variable ``JENNYDB_URL``; ``agent`` to
    ``JENNYDB_AGENT`` and then to ``agent-`` plus six random characters; ``model`` and
    ``session`` to ``JENNYDB_MODEL`` and ``JENNYDB_SESSION``.
    """
    url = url or os.environ.get("JENNYDB_URL")
    if not url or not url.strip():
        raise ConnectionFailed(
            "No database connection string was given.",
            "Check JENNYDB_URL and that the database is reachable.",
        )
    agent = agent or os.environ.get("JENNYDB_AGENT") or f"agent-{secrets.token_hex(3)}"
    model = model or os.environ.get("JENNYDB_MODEL") or None
    session = session or os.environ.get("JENNYDB_SESSION") or None
    return Database(_native.Database.connect(url, agent, model, session))


__all__ = [
    "FORMAT_VERSION",
    "__version__",
    "connect",
    "Database",
    "Branch",
    "Gate",
    "NodeRef",
    "Node",
    "CommitInfo",
    "RefInfo",
    "Diff",
    "MergeRequest",
    "Conflict",
    "Lease",
    "Stats",
    "Link",
    "Impact",
    "ImpactItem",
    "AccessRule",
    "Principal",
    "Page",
    "Error",
    "NotInitialized",
    "ConnectionFailed",
    "SchemaMismatch",
    "PermissionDenied",
    "RefProtected",
    "RefNotFound",
    "RefExists",
    "RefConflict",
    "NodeNotFound",
    "CommitNotFound",
    "AmbiguousId",
    "InvalidArgument",
    "InvalidAttrs",
    "InvalidPath",
    "PayloadTooLarge",
    "LeaseHeld",
    "VersionMismatch",
    "GateRejected",
    "MergeFailed",
    "CorruptObject",
    "Internal",
]
