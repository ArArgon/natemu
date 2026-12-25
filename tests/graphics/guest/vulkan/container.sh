#!/bin/bash
# container.sh: the guest of graphics/vulkan: venus-test (this folder), the graphics guests' Mesa (/work/mesa.tar.zst, ../mesa), BusyBox and the
# virtio-gpu modules of the kernel natemu's tests boot (tests/resources.toml debian-kernel), as one initramfs, /work/guest.cpio.zst. Only
# what the program loads goes in. testkit runs it in the amd64 Debian builder (testkit/inputs.py:mesa_guest); packages.txt pins the packages.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
KR=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KR" ] || KR=/usr/share/keyrings/debian-archive-keyring.pgp
rm -f /etc/apt/sources.list.d/* /etc/apt/sources.list
echo "deb [signed-by=$KR check-valid-until=no] http://snapshot.debian.org/archive/debian/20261120T000000Z/ trixie main" > /etc/apt/sources.list
apt-get -o Acquire::Retries=5 update -qq
apt-get -o Acquire::Retries=5 install -y -qq --no-install-recommends busybox-static libvulkan1 libdrm2 libexpat1 zlib1g libzstd1 libudev1 \
  libwayland-client0 libx11-xcb1 libxcb-dri3-0 libxcb-present0 libxcb-randr0 libxcb-shm0 libxcb-sync1 libxcb-xfixes0 libxshmfence1 \
  libdisplay-info2 gcc libc6-dev libvulkan-dev libdrm-dev glslang-tools curl ca-certificates kmod xz-utils zstd cpio >/dev/null
dpkg-query -W -f='${Package} ${Version}
' | LC_ALL=C sort > /packages.txt
[ -f /recipe/packages.txt ] || { cp /packages.txt /work/; echo "no packages.txt pins: wrote /work/packages.txt" >&2; exit 1; }
diff /recipe/packages.txt /packages.txt >&2 || { echo "the installed packages differ from packages.txt (above: < pinned, > installed)" >&2; exit 1; }
KVER=6.12.107+deb13-amd64
KDEB_SHA=7794643cf4560de2a7e3b069e8ca8511ad2a568d652ea285f0fe051f79bc9e99            # = tests/resources.toml debian-kernel
KDEB_URL=http://snapshot.debian.org/archive/debian/20260915T000000Z/pool/main/l/linux-signed-amd64/linux-image-${KVER}_6.12.107-1_amd64.deb
APPLETS="sh mount mkdir cat cut uname nproc sleep dmesg tail grep sed tr ls sync stty poweroff modprobe pidof echo"
tar -C / --zstd -xf /work/mesa.tar.zst; rm /work/mesa.tar.zst
B=$(mktemp -d); R=$B/root; cd "$B"
for s in address.comp pattern.comp triangle.vert triangle.frag; do
  glslangValidator -V $([ $s = address.comp ] && echo --target-env vulkan1.2) --quiet --vn "${s/./_}" -o "$s.h" "/recipe/$s"
done
mkdir -p "$R"/{usr/bin,usr/lib,usr/lib64,dev,proc,sys}; mkdir -m 1777 "$R/tmp"
for l in bin lib lib64; do ln -s usr/$l "$R/$l"; done
gcc -std=gnu17 -O2 -march=x86-64 -mtune=generic -Wall -Wextra -Werror -I"$B" /recipe/venus-test.c -o "$R/venus-test" -lvulkan
strip "$R/venus-test"
install -m 755 "$(command -v busybox)" "$R/usr/bin/"; for a in $APPLETS; do ln -s busybox "$R/usr/bin/$a"; done
D=/opt/mesa/lib/libvulkan_virtio.so
install -D -m 644 /opt/mesa/share/vulkan/icd.d/virtio_icd.x86_64.json "$R/opt/mesa/icd.json"; install -D -m 755 $D "$R$D"
ldd "$R/venus-test" $D | awk '/not found/ {bad = 1; print > "/dev/stderr"} $2 == "=>" {print $3} $1 ~ /^\/lib64/ {print $1} END {exit bad}' > libs
sed 's,^/lib,/usr/lib,' libs | LC_ALL=C sort -u | while read -r f; do install -D -m 755 "$(realpath "$f")" "$R$f"; done
curl -fsSL --retry 5 -o kernel.deb "$KDEB_URL"; echo "$KDEB_SHA  kernel.deb" | sha256sum -c --quiet -; dpkg -x kernel.deb kernel
[ -d kernel/lib/modules ] || ln -s usr/lib kernel/lib
depmod -b kernel "$KVER"; M=usr/lib/modules/$KVER; mkdir -p "$R/$M"
modprobe -d "$B/kernel" --set-version "$KVER" --show-depends virtio_gpu | awk '$1 == "insmod" {print $2}' | while read -r f; do
  t=$R/$M/${f#*/modules/"$KVER"/}; mkdir -p "$(dirname "$t")"; xz -dc "$f" > "${t%.xz}"      # uncompressed: BusyBox's modprobe
done
find "$R/$M" -name virtio-gpu.ko | grep -q . || { echo 'no virtio-gpu.ko' >&2; exit 1; }
cp kernel/$M/modules.{order,builtin,builtin.modinfo} "$R/$M/"; depmod -b "$R" "$KVER"
install -m 755 /recipe/init "$R/init"; mknod -m 600 "$R/dev/console" c 5 1; find "$R" -exec touch -h -d @0 {} +
(cd "$R" && find . -mindepth 1 -printf '%P\n' | LC_ALL=C sort | cpio -o -H newc --reproducible -R 0:0 --quiet) | zstd -q -T0 -19 -o /work/guest.cpio.zst
truncate -s %4 /work/guest.cpio.zst
