#!/bin/bash
# container.sh of the `ovmf-24mhz` input (tests/boot/built_inputs.py:ovmf_24mhz): the stock OVMF recipe, unchanged, with
# `--pcd gEfiMdePkgTokenSpaceGuid.PcdFSBClock=24000000` added to its `build` command: natemu's APIC crystal is 24 MHz
# (CPUID leaf 15H), where OvmfPkgX64.dsc assumes 1 GHz. /recipe holds this wrapper as container.sh, the stock folder's
# files (tools/boot/ovmf: container.sh as stock.sh, debs.sha256), and nothing else. The stock recipe is kept apart so
# that the stock `ovmf` input's cache key never depends on this file.
# The build's own record of the value goes to build.log (the AutoGen.h files' PcdFSBClock and the PCD report's line).
set -euo pipefail
PCD=gEfiMdePkgTokenSpaceGuid.PcdFSBClock=24000000
sed "s|-D SECURE_BOOT_ENABLE=FALSE|& --pcd $PCD|" /recipe/stock.sh > /tmp/ovmf-24mhz.sh
[ "$(grep -c -- "--pcd $PCD" /tmp/ovmf-24mhz.sh)" = 1 ] || { echo 'the stock recipe has no build line to add the PCD to' >&2; exit 1; }
# the stock recipe appends its tool versions to build.log last; record the PCD's evidence before they are.
sed -i 's|^{ gcc --version|{ echo "PcdFSBClock in the generated AutoGen.h files:"; grep -rh --include=AutoGen.h "_PCD_VALUE_PcdFSBClock\\b" $B \| sort \| uniq -c \|\| true\n  echo "PcdFSBClock in report.txt:"; grep -n PcdFSBClock /work/report.txt \|\| true; } >> $log\n&|' /tmp/ovmf-24mhz.sh
grep -q 'PcdFSBClock in report.txt' /tmp/ovmf-24mhz.sh || { echo 'the stock recipe has no tool-version line to put the evidence before' >&2; exit 1; }
exec bash /tmp/ovmf-24mhz.sh
