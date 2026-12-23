"""natemu's comparison with KVM's locked registers in tests/boot/run_ovmf.py (case ovmf-natemu)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json

import run_ovmf as ovmf


def diffs(monkeypatch, found, regs={'rax': 1}):
    def lookup(k):
        if found is None: raise ovmf.answers.Missing(k)
        return found
    monkeypatch.setattr(ovmf.answers, 'MISSING', set())     # else this process exits as one that lacked an answer
    monkeypatch.setattr(ovmf.answers, 'lookup', lookup)
    monkeypatch.setattr(ovmf, 'key', lambda *a: 'k')
    return ovmf.kvm_diffs('reset', {'regs': regs}, {})


def test_the_registers_are_compared_with_kvms(monkeypatch):
    entry = ovmf.answers.Entry('x', json.dumps({'regs': {'rax': 1}}))
    assert diffs(monkeypatch, entry) == []
    assert diffs(monkeypatch, entry, {'rax': 2}) == ["rax 2 != KVM's 0x1"]
    assert diffs(monkeypatch, entry, {}) == ["rax None != KVM's 0x1"]


def test_a_lock_without_the_value_fails(monkeypatch):
    for found in (ovmf.answers.Entry('x'), None):
        assert diffs(monkeypatch, found) == ['no KVM answer locked with its registers']
