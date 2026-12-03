"""Smoke samples: smoke is a quick sample of each family, so a case a run keeps only because it is a smoke case (the
smoke tier, or the affected tier for a family no change touched) runs a sample of its items, not its whole corpus. The
gate, a case named by path or -k without a tier, and the affected families run every item.

The framework chooses the sample: a runner case gets NATEMU_TEST_SAMPLE=ITEMS in its environment, and a script whose
items are independent takes them through tests/lib/shard.py (`take`, or `sample` for an unsharded list), which then
keeps ITEMS of them spread evenly over the list. A script that does not use it runs whole, as before.

The selection (controller) records the sampled cases in TESTKIT_SAMPLED, which the workers inherit, as they inherit the
run's pinned artifacts. A sampled case's duration is recorded under its own key, so the gate's placement keeps the
whole case's time."""
import json
import os

ENV = 'TESTKIT_SAMPLED'         # controller -> workers: the nodeids that run as a smoke sample (JSON list)
SCRIPT_ENV = 'NATEMU_TEST_SAMPLE'
ITEMS = 32                       # items a sampled case runs: a few seconds of programs on a performance core
SUFFIX = ' [smoke sample]'


def set_sampled(nodeids) -> None:
    os.environ[ENV] = json.dumps(sorted(nodeids))


def sampled() -> frozenset:
    try: return frozenset(json.loads(os.environ.get(ENV) or '[]'))
    except ValueError: return frozenset()


def is_sampled(nodeid: str) -> bool:
    return nodeid in sampled()


def duration_key(nodeid: str) -> str:
    """The key of the item's recorded duration: a sampled run is not the whole case's time."""
    return nodeid + SUFFIX if is_sampled(nodeid) else nodeid
