"""The correctness family's rule (spec R2.13)."""


def applies(suite, case, variant, met):
    if suite == 'i386' and variant.get('debug.translation.tier0') is False:
        if case != 'part-0' or variant.get('machine.vcpus') != 1:
            return 'fexc cross-check runs on part-0 (hello + QEMU tests/tcg/i386) at 1 vCPU'
    return None
