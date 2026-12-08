"""The format test vectors, through the Python SDK (SPEC 13.1: the byte format is
checked on the Rust side and on the Python side).

Every node vector in testdata/vectors is written with ``Branch.put``; the id must be
the one in the file, and what is read back must be what the file says.
"""

import json
import pathlib

import pytest

VECTORS = pathlib.Path(__file__).resolve().parents[2] / "testdata" / "vectors"
NODE_VECTORS = sorted(VECTORS.glob("node_*.json"))


def data(spec):
    """The bytes a vector describes (see testdata/vectors/README.md)."""
    if "utf8" in spec:
        return spec["utf8"].encode("utf-8")
    if "hex" in spec:
        return bytes.fromhex(spec["hex"])
    if "repeat" in spec:
        return data(spec["repeat"]) * spec["times"]
    if "concat" in spec:
        return b"".join(data(part) for part in spec["concat"])
    raise NotImplementedError(sorted(spec))


def test_the_vectors_are_there():
    assert len(NODE_VECTORS) >= 9


@pytest.mark.parametrize("path", NODE_VECTORS, ids=lambda p: p.stem)
def test_node_vector(db, path):
    vector = json.loads(path.read_text(encoding="utf-8"))
    given, expected = vector["input"], vector["expected"]
    content = data(given["content"]) if "content" in given else None
    attrs = json.loads(given["attrs"]) if "attrs" in given else None

    br = db.branch(task="vectors")
    ref = br.put(
        given["kind"],
        content,
        content_type=given.get("content_type"),
        attrs=attrs,
        derived_from=given.get("derived_from"),
        ordered=given.get("ordered", False),
        canonical_key=given.get("canonical_key"),
        split_json=given.get("split_json", True),
    )
    assert ref.id == expected["id"]

    br.commit()
    stored = db._native.read(ref.id)
    if "read_back" not in expected:
        assert stored is None
    else:
        assert len(stored) == expected["read_back"]["len"]
        if "hex" in expected["read_back"]:
            assert stored.hex() == expected["read_back"]["hex"]
