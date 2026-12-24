"""The correctness family's rule (spec R2.13): libm32's accurate-mode variant runs only with AFP absent or hidden, where
accurate mode differs from fast mode (docs/design/floating-point.md); with AFP, fast mode is already exact."""


def applies(suite, case, variant, met):
    if suite == 'libm32' and variant.get('engine.fp') == 'accurate' and variant.get('host.afp') is not False:
        return 'accurate mode changes nothing on a host with AFP (docs/design/floating-point.md)'
    if suite == 'i386' and variant.get('debug.translation.tier0') is False:
        if case != 'part-0' or variant.get('machine.vcpus') != 1:
            return 'fexc cross-check runs on part-0 (hello + QEMU tests/tcg/i386) at 1 vCPU'
    return None
