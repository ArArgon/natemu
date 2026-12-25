#!/bin/bash
# container.sh: the Vulkan conformance program (VK-GL-CTS vulkan-cts-1.4.1.1's deqp-vk, headless, unpatched) for graphics/cts, as an archive that the
# kernel unpacks over graphics/vulkan's guest: its /venus-test runs a list of cases instead. testkit runs it in the amd64 Debian builder
# (testkit/inputs.py:graphics_overlay). The sources, 2.3 GB, are fetched by commit and stay in the container; packages.txt pins the packages.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
KR=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KR" ] || KR=/usr/share/keyrings/debian-archive-keyring.pgp
rm -f /etc/apt/sources.list.d/* /etc/apt/sources.list
echo "deb [signed-by=$KR check-valid-until=no] http://snapshot.debian.org/archive/debian/20261120T000000Z/ trixie main" > /etc/apt/sources.list
apt-get -o Acquire::Retries=5 update -qq
apt-get -o Acquire::Retries=5 install -y -qq --no-install-recommends g++ cmake ninja-build python3 python3-lxml git ca-certificates pkg-config busybox-static zstd cpio >/dev/null
dpkg-query -W -f='${Package} ${Version}
' | LC_ALL=C sort > /packages.txt
[ -f /recipe/packages.txt ] || { cp /packages.txt /work/; echo "no packages.txt pins: wrote /work/packages.txt" >&2; exit 1; }
diff /recipe/packages.txt /packages.txt >&2 || { echo "the installed packages differ from packages.txt (above: < pinned, > installed)" >&2; exit 1; }
COMMIT=aae816a8179e508e2e5f5f6fb41d71041bbf959d
mkdir /src; cd /src; git init -q; git remote add origin https://github.com/KhronosGroup/VK-GL-CTS.git
git fetch -q --depth 1 origin $COMMIT; git checkout -q FETCH_HEAD
{ python3 external/fetch_sources.py                       # each by the commit or SHA-256 the pinned commit names
  cmake -S . -B /build -G Ninja -DDEQP_TARGET=vulkan_headless -DCMAKE_BUILD_TYPE=Release -DSELECTED_BUILD_TARGETS=deqp-vk
  ninja -C /build -j"$(nproc)" deqp-vk; } > /work/build.log 2>&1 || { tail -n 40 /work/build.log >&2; exit 1; }
R=/root/fs; mkdir -p $R/cts/data $R/usr/lib/x86_64-linux-gnu; install -m 755 /recipe/venus-test "$R/venus-test"
strip -o $R/cts/deqp-vk /build/external/vulkancts/modules/vulkan/deqp-vk; install -m 755 "$(command -v busybox)" $R/cts/busybox
ldd $R/cts/deqp-vk | awk '/not found/ {bad = 1; print > "/dev/stderr"} $2 == "=>" {print $3} END {exit bad}' | while read -r f; do cp "$(realpath "$f")" "$R/usr/lib/x86_64-linux-gnu/$(basename "$f")"; done
tar -C external/vulkancts/data --exclude vulkan/video -cf - vulkan | tar -C $R/cts/data -xf -       # no video: Venus has none
find $R -exec touch -h -d @0 {} +
(cd $R && find . -mindepth 1 -printf '%P\n' | LC_ALL=C sort | cpio -o -H newc --reproducible -R 0:0 --quiet) | zstd -q -T0 -15 -o /work/cts.cpio.zst
truncate -s %4 /work/cts.cpio.zst
