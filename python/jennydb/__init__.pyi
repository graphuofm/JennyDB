"""Type stubs for the JennyDB Python SDK (SPEC section 7)."""

import datetime
from contextlib import AbstractContextManager
from typing import Any, Generic, Iterable, Protocol, Sequence, TypeVar

FORMAT_VERSION: int
__version__: str

_T = TypeVar("_T")

class NodeRef:
    id: str
    short_id: str
    def __init__(self, id: str, short_id: str) -> None: ...

class Node:
    id: str
    short_id: str
    kind: str
    content_type: str
    size: int | None
    attrs: dict[str, Any]
    derived_from: list[str]
    canonical_key: str | None
    preview: str | None
    created_at: datetime.datetime
    content: bytes | str | dict[str, Any] | list[Any] | None
    def __init__(
        self,
        id: str,
        short_id: str,
        kind: str,
        content_type: str,
        size: int | None,
        attrs: dict[str, Any],
        derived_from: list[str],
        canonical_key: str | None,
        preview: str | None,
        created_at: datetime.datetime,
        content: bytes | str | dict[str, Any] | list[Any] | None = None,
    ) -> None: ...

class Link:
    relation: str
    from_: str
    to: str
    def __init__(self, relation: str, from_: str, to: str) -> None: ...

class ImpactItem:
    node: Node
    depth: int
    on_ref: bool
    link: Link | None
    authors: list[str]
    replaced: bool
    def __init__(self, node: Node, depth: int, on_ref: bool, link: Link | None, authors: list[str], replaced: bool = False) -> None: ...

class Impact:
    node: Node
    authors: list[str]
    items: list[ImpactItem]
    total: int
    def __init__(self, node: Node, authors: list[str], items: list[ImpactItem], total: int) -> None: ...

class CommitInfo:
    id: str
    short_id: str
    parents: list[str]
    author: str
    message: str | None
    generation: int
    created_at: datetime.datetime
    def __init__(
        self,
        id: str,
        short_id: str,
        parents: list[str],
        author: str,
        message: str | None,
        generation: int,
        created_at: datetime.datetime,
    ) -> None: ...

class RefInfo:
    name: str
    commit_id: str
    kind: str
    protected: bool
    owner: str
    expires_at: datetime.datetime | None
    updated_at: datetime.datetime
    def __init__(
        self,
        name: str,
        commit_id: str,
        kind: str,
        protected: bool,
        owner: str,
        expires_at: datetime.datetime | None,
        updated_at: datetime.datetime,
    ) -> None: ...

class Diff:
    only_in_a: list[NodeRef]
    only_in_b: list[NodeRef]
    path_changes: list[tuple[str, str | None, str | None]]
    def __init__(
        self,
        only_in_a: list[NodeRef],
        only_in_b: list[NodeRef],
        path_changes: list[tuple[str, str | None, str | None]],
    ) -> None: ...

class MergeRequest:
    id: int
    source: str
    target: str
    status: str
    result_commit: str | None
    error_code: str | None
    error_detail: str | None
    def __init__(
        self,
        id: int,
        source: str,
        target: str,
        status: str,
        result_commit: str | None,
        error_code: str | None,
        error_detail: str | None,
    ) -> None: ...

class Conflict:
    id: int
    target: str
    path: str
    base_node: str | None
    ours_node: str | None
    theirs_node: str | None
    status: str
    def __init__(
        self,
        id: int,
        target: str,
        path: str,
        base_node: str | None,
        ours_node: str | None,
        theirs_node: str | None,
        status: str,
    ) -> None: ...

class Lease:
    key: str
    holder: str
    expires_at: datetime.datetime
    def __init__(self, key: str, holder: str, expires_at: datetime.datetime) -> None: ...

class Stats:
    produced_bytes: int
    stored_bytes: int
    dedup_ratio: float | None
    objects: int
    nodes: int
    commits: int
    refs: int
    def __init__(
        self,
        produced_bytes: int,
        stored_bytes: int,
        dedup_ratio: float | None,
        objects: int,
        nodes: int,
        commits: int,
        refs: int,
    ) -> None: ...

class AccessRule:
    id: int
    role: str
    action: str
    pattern: str
    note: str | None
    granted_by: str
    granted_at: datetime.datetime
    revoked_by: str | None
    revoked_at: datetime.datetime | None
    def __init__(
        self,
        id: int,
        role: str,
        action: str,
        pattern: str,
        note: str | None,
        granted_by: str,
        granted_at: datetime.datetime,
        revoked_by: str | None,
        revoked_at: datetime.datetime | None,
    ) -> None: ...

class Principal:
    role: str
    name: str
    kind: str
    contact: str | None
    responsible: str | None
    updated_by: str
    updated_at: datetime.datetime
    def __init__(
        self,
        role: str,
        name: str,
        kind: str,
        contact: str | None,
        responsible: str | None,
        updated_by: str,
        updated_at: datetime.datetime,
    ) -> None: ...

class Page(Generic[_T]):
    items: list[_T]
    next_cursor: str | None
    def __init__(self, items: list[_T], next_cursor: str | None) -> None: ...

class Gate(Protocol):
    def check(self, nodes: list[Node]) -> tuple[bool, str]: ...

NodeId = str | NodeRef | Node
Content = str | bytes | bytearray | memoryview | dict[str, Any] | list[Any] | None

class Branch:
    name: str
    def __init__(self, native: Any, name: str) -> None: ...  # made by Database.branch()
    def put(
        self,
        kind: str,
        content: Content = None,
        *,
        content_type: str | None = None,
        attrs: dict[str, Any] | None = None,
        derived_from: Iterable[NodeId] | None = None,
        ordered: bool = False,
        canonical_key: str | None = None,
        split_json: bool = True,
    ) -> NodeRef: ...
    def link(self, from_: NodeId, to: NodeId, relation: str, *, note: str | None = None) -> NodeRef: ...
    def retract(self, node_id: NodeId) -> None: ...
    def set_path(self, path: str, node_id: NodeId | None) -> None: ...
    def commit(self, message: str | None = None, *, idempotency_key: str | None = None) -> CommitInfo: ...
    def discard(self) -> None: ...
    def head(self) -> CommitInfo: ...
    def nodes(
        self,
        *,
        kind: str | None = None,
        where: dict[str, Any] | None = None,
        limit: int = 50,
        cursor: str | None = None,
    ) -> Page[Node]: ...
    def get_path(self, path: str) -> Node | None: ...
    def delete(self) -> None: ...

class Database:
    def __init__(self, native: Any) -> None: ...  # made by connect()
    @property
    def agent(self) -> str: ...
    def branch(
        self,
        name: str | None = None,
        *,
        from_: str = "main",
        task: str | None = None,
        ttl_days: int | None = 7,
    ) -> Branch: ...
    def checkout(self, name: str) -> Branch: ...
    def branches(
        self, prefix: str | None = None, *, limit: int = 50, cursor: str | None = None
    ) -> Page[RefInfo]: ...
    def get(self, node_id: NodeId, *, full: bool = False) -> Node: ...
    def read(self, node_id: NodeId) -> bytes | str | dict[str, Any] | list[Any] | None: ...
    def log(self, ref: str = "main", *, limit: int = 20) -> list[CommitInfo]: ...
    def diff(self, a: str, b: str) -> Diff: ...
    def derivation(self, node_id: NodeId, *, depth: int = 5) -> list[tuple[Node, int]]: ...
    def impact(self, node_id: NodeId, *, ref: str = "main", depth: int = 5, limit: int = 100) -> Impact: ...
    def stats(self) -> Stats: ...
    def merge_request(
        self, source: str, *, into: str = "main", policy: dict[str, Any] | None = None
    ) -> MergeRequest: ...
    def merge_status(self, request_id: int) -> MergeRequest: ...
    def merge(
        self,
        source: str,
        *,
        into: str,
        policy: dict[str, Any] | None = None,
        gates: Sequence[Gate] = (),
    ) -> CommitInfo: ...
    def conflicts(self, *, target: str = "main", status: str = "open") -> list[Conflict]: ...
    def resolve_conflict(self, conflict_id: int, node_id: NodeId | None) -> CommitInfo: ...
    def claim(self, key: str, *, ttl_seconds: int = 600) -> Lease | None: ...
    def lease(self, key: str, *, ttl_seconds: int = 600) -> AbstractContextManager[Lease]: ...
    def release(self, key: str) -> None: ...
    def kv_get(self, key: str) -> tuple[Any, int] | None: ...
    def kv_set(self, key: str, value: Any, *, expected_version: int) -> int: ...
    def access_rules(self, *, include_revoked: bool = False) -> list[AccessRule]: ...
    def grant_access(self, role: str, action: str, pattern: str, *, note: str | None = None) -> AccessRule: ...
    def revoke_access(self, rule_id: int) -> AccessRule: ...
    def allowed(self, role: str, action: str, name: str) -> bool: ...
    def principals(self) -> list[Principal]: ...
    def set_principal(
        self,
        role: str,
        *,
        name: str,
        kind: str = "person",
        contact: str | None = None,
        responsible: str | None = None,
    ) -> Principal: ...
    def remove_principal(self, role: str) -> bool: ...

def connect(
    url: str | None = None,
    *,
    agent: str | None = None,
    model: str | None = None,
    session: str | None = None,
) -> Database: ...

class Error(Exception):
    code: str
    message: str
    hint: str
    def __init__(self, message: str = "", hint: str = "") -> None: ...

class NotInitialized(Error): ...
class ConnectionFailed(Error): ...
class SchemaMismatch(Error): ...
class PermissionDenied(Error): ...
class RefProtected(Error): ...
class RefNotFound(Error): ...
class RefExists(Error): ...
class RefConflict(Error): ...
class NodeNotFound(Error): ...
class CommitNotFound(Error): ...
class AmbiguousId(Error): ...
class InvalidArgument(Error): ...
class InvalidAttrs(Error): ...
class InvalidPath(Error): ...
class PayloadTooLarge(Error): ...
class LeaseHeld(Error): ...
class VersionMismatch(Error): ...
class GateRejected(Error): ...
class MergeFailed(Error): ...
class CorruptObject(Error): ...
class Internal(Error): ...
