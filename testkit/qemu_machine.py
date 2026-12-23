"""The QEMU natemu's guest benchmarks are compared with: its binary, its board and the CPU model closest to natemu's profile that
TCG boots. The runners in tests/bench, tests/devices and tests/io and the tools in tools/bench start it with these."""

QEMU = '/opt/homebrew/bin/qemu-system-x86_64'


QMACHINE = 'pc-i440fx-11.1'   # what `pc` named in QEMU 11.1.2 (the November 14 round); pinned
# natemu's /proc/cpuinfo flags but: QEMU lacks xsavec (TCG implements no XSAVEC), nonstop_tsc and tsc_known_freq (TCG offers
# no invtsc and no leaf 15H), and mce and mca: natemu presents them with no bank since December 2 (Windows requires them;
# Linux's machine-check code then has nothing to poll), QEMU's TCG would present banks, so they stay off there and Linux's
# machine-check work is nil on both.
QCPU = 'Haswell,-pcid,-hle,-rtm,-invpcid,-tsc-deadline,-erms,-mca,-mce,+sha-ni,+adx,+clflushopt,+clwb,+smep,+umip'   # qcmp-20261103-01's like-for-like model
