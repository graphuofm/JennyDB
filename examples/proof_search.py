"""Several agents prove a theorem together.

A small, self-contained picture of how JennyDB is meant to be used. There is no
language model in it: the "provers" are threads that pretend to think. What is real is
everything they do with their results.

- Each prover looks at what main already knows, claims a lemma so that nobody else
  works on it, proves it on its own branch, cites the facts it used, and hands the
  branch in.
- A reviewer merges the branches into main through a gate that only lets verified
  results pass. One prover is sloppy; its work is refused, with the reason.
- At the end, the theorem on main can be traced back to the axioms, and to who proved
  what.

Run it against an initialized database, connected as a role that may merge into main
(the owner, or a member of jennydb_merger):

    export JENNYDB_URL='postgresql://...'
    python examples/proof_search.py
"""

import queue
import threading
import time

import jennydb

LEMMAS = ["lemma-1", "lemma-2", "lemma-3", "lemma-4", "lemma-5", "lemma-6"]
SLOPPY = "prover-3"  # forgets to check its proofs


class OnlyVerified:
    """A merge gate: every new result must say that its proof was checked."""

    name = "only-verified"

    def check(self, nodes):
        for node in nodes:
            if node.kind == "result" and not node.attrs.get("verified"):
                return False, f"{node.short_id} ({node.attrs.get('lemma')}) has no checked proof"
        return True, "every result is verified"


def seed(db):
    """The goal and the axioms, put on main by the librarian."""
    br = db.branch("library/seed")
    axioms = [br.put("axiom", f"Axiom {i}: ...", attrs={"topic": "theorem-1"}) for i in (1, 2, 3)]
    goal = br.put(
        "goal",
        {"statement": "Theorem 1", "needs": LEMMAS},
        attrs={"topic": "theorem-1"},
        derived_from=axioms,
    )
    br.set_path("theorem-1/goal", goal)
    br.commit("state the goal")
    db.merge(br.name, into="main")


def prover(name, finished):
    db = jennydb.connect(agent=name, model="pretend-prover")  # reads JENNYDB_URL
    main = db.checkout("main")
    for lemma in LEMMAS:
        # Claim the lemma. If someone else has it, move on.
        if db.claim(f"theorem-1/{lemma}", ttl_seconds=120) is None:
            continue
        # Someone may have finished it before the claim: do not redo existing work.
        if main.nodes(kind="result", where={"lemma": lemma}).items:
            continue
        # What is known so far: the axioms, and the lemmas already merged.
        known = main.nodes(where={"topic": "theorem-1"}).items
        used = [n for n in known if n.kind in ("axiom", "result")][:3]

        time.sleep(0.05)  # think
        br = db.branch(task=lemma)
        br.put(
            "result",
            f"{lemma} holds. Proof by {name}, from {len(used)} known facts.",
            attrs={"topic": "theorem-1", "lemma": lemma, "verified": name != SLOPPY},
            derived_from=used,
        )
        br.commit(f"prove {lemma}")
        finished.put((name, lemma, br.name))
    finished.put((name, None, None))


def main():
    db = jennydb.connect(agent="reviewer")
    seed(db)

    finished = queue.Queue()
    names = [f"prover-{i}" for i in range(1, 5)]
    threads = [threading.Thread(target=prover, args=(name, finished)) for name in names]
    for t in threads:
        t.start()

    # The reviewer merges branches as they come in.
    working, refused = len(names), []
    while working:
        name, lemma, branch = finished.get()
        if lemma is None:
            working -= 1
            continue
        try:
            db.merge(branch, into="main", gates=[OnlyVerified()])
            print(f"merged   {lemma} by {name}")
            db.release(f"theorem-1/{lemma}")
        except jennydb.GateRejected as e:
            print(f"refused  {lemma} by {name}: {e.hint}")
            refused.append(lemma)
    for t in threads:
        t.join()

    # The refused lemmas are still open. The reviewer proves them properly.
    main_branch = db.checkout("main")
    for lemma in refused:
        br = db.branch(task=f"{lemma}-again")
        axioms = main_branch.nodes(kind="axiom").items
        br.put(
            "result",
            f"{lemma} holds. Proof by reviewer, checked.",
            attrs={"topic": "theorem-1", "lemma": lemma, "verified": True},
            derived_from=axioms,
        )
        br.commit(f"prove {lemma} again")
        db.merge(br.name, into="main", gates=[OnlyVerified()])
        print(f"merged   {lemma} by reviewer")

    # The theorem, from everything on main.
    lemmas = main_branch.nodes(kind="result", where={"topic": "theorem-1"}).items
    br = db.branch(task="theorem-1")
    theorem = br.put(
        "theorem",
        {"statement": "Theorem 1", "from": sorted(n.attrs["lemma"] for n in lemmas)},
        attrs={"topic": "theorem-1", "verified": True},
        derived_from=lemmas,
    )
    br.set_path("theorem-1/proof", theorem)
    br.commit("assemble theorem 1")
    db.merge(br.name, into="main", gates=[OnlyVerified()])

    print("\nWhere theorem 1 comes from:")
    for node, depth in db.derivation(theorem, depth=3):
        label = node.attrs.get("lemma") or node.kind
        print(f"  {'  ' * depth}{node.short_id}  {label}")

    print("\nHistory of main:")
    for commit in db.log("main", limit=12):
        print(f"  {commit.short_id}  {commit.author:<10} {commit.message or ''}")

    stats = db.stats()
    print(f"\n{stats.nodes} facts, {stats.commits} commits, {stats.refs} branches.")


if __name__ == "__main__":
    main()
