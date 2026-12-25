#!/bin/bash
# container.sh: the weston guest of graphics/desktop, as one initramfs, /work/guest.cpio.zst: weston, seatd, quads.c, the graphics guests' Mesa
# (/work/mesa.tar.zst, ../mesa), BusyBox and the virtio-gpu modules of the kernel natemu's tests boot (tests/resources.toml debian-kernel).
# testkit runs it in the amd64 Debian builder (testkit/inputs.py:mesa_guest); packages.txt pins the packages.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
KR=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KR" ] || KR=/usr/share/keyrings/debian-archive-keyring.pgp
rm -f /etc/apt/sources.list.d/* /etc/apt/sources.list
echo "deb [signed-by=$KR check-valid-until=no] http://snapshot.debian.org/archive/debian/20261120T000000Z/ trixie main" > /etc/apt/sources.list
apt-get -o Acquire::Retries=5 update -qq
apt-get -o Acquire::Retries=5 install -y -qq --no-install-recommends busybox-static weston seatd xkb-data libegl1 libgles2 libgl1 libvulkan1 libdrm2 libexpat1 zlib1g \
  libzstd1 libudev1 libx11-xcb1 libxcb-dri3-0 libxcb-present0 libxcb-randr0 libxcb-shm0 libxcb-sync1 libxcb-xfixes0 libxshmfence1 libdisplay-info2 fonts-dejavu-core \
  gcc libc6-dev libwayland-dev libegl-dev libgles-dev wayland-protocols curl ca-certificates kmod xz-utils zstd cpio >/dev/null
dpkg-query -W -f='${Package} ${Version}
' | LC_ALL=C sort > /packages.txt
[ -f /recipe/packages.txt ] || { cp /packages.txt /work/; echo "no packages.txt pins: wrote /work/packages.txt" >&2; exit 1; }
diff /recipe/packages.txt /packages.txt >&2 || { echo "the installed packages differ from packages.txt (above: < pinned, > installed)" >&2; exit 1; }
KVER=6.12.107+deb13-amd64
KDEB_SHA=7794643cf4560de2a7e3b069e8ca8511ad2a568d652ea285f0fe051f79bc9e99            # = tests/resources.toml debian-kernel
KDEB_URL=http://snapshot.debian.org/archive/debian/20260915T000000Z/pool/main/l/linux-signed-amd64/linux-image-${KVER}_6.12.107-1_amd64.deb
APPLETS="sh mount mkdir cat sleep dmesg tail sed modprobe echo"
tar -C / --zstd -xf /work/mesa.tar.zst; rm /work/mesa.tar.zst
B=$(mktemp -d); R=$B/root; cd "$B"
X=/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml; wayland-scanner client-header $X xdg-shell.h; wayland-scanner private-code $X xdg-shell.c
mkdir -p "$R"/{usr/bin,usr/lib,usr/lib64,usr/share,dev,proc,sys,etc}; mkdir -m 1777 "$R/tmp"
for l in bin lib lib64; do ln -s usr/$l "$R/$l"; done
gcc -std=gnu17 -O2 -march=x86-64 -mtune=generic -Wall -Wextra -Werror -I"$B" /recipe/quads.c -o "$R/usr/bin/quads" xdg-shell.c -lwayland-client -lwayland-egl -lEGL -lGLESv2
install -m 755 "$(command -v busybox)" "$R/usr/bin/"; for a in $APPLETS; do ln -s busybox "$R/usr/bin/$a"; done
install -m 755 /usr/bin/weston "$(command -v seatd)" "$R/usr/bin/"
# weston's display backend, renderer and shell (its others bring FFmpeg and more), the fonts and keymaps they read, and Mesa: by their folders; then every library any of them names
L=usr/lib/x86_64-linux-gnu
(cd / && cp -a --parents $L/libweston-14/{drm-backend,gl-renderer}.so $L/weston/desktop-shell.so usr/libexec/weston-{desktop-shell,keyboard} usr/share/weston usr/share/X11/xkb usr/share/fonts/truetype/dejavu etc/fonts usr/share/fontconfig \
  opt/mesa/lib $L/weston/libexec_weston.so* $L/libEGL.so.1* $L/libGLESv2.so.2* $L/libvulkan.so.1* "$R/")
[ -e "$R/usr/share/X11/xkb/rules" ] || { rm -rf "$R/usr/share/X11/xkb"; cp -rL /usr/share/X11/xkb "$R/usr/share/X11/xkb"; }
install -D -m 644 /opt/mesa/share/glvnd/egl_vendor.d/50_mesa.json "$R/opt/mesa/share/glvnd/egl_vendor.d/50_mesa.json"
install -m 644 /opt/mesa/share/vulkan/icd.d/virtio_icd.x86_64.json "$R/opt/mesa/icd.json"; install -m 644 /recipe/weston.ini "$R/etc/weston.ini"
{ find "$R" -type f \( -name '*.so*' -o -perm -100 \) -print0 | LD_LIBRARY_PATH=/opt/mesa/lib:/$L/weston:$(echo /$L/libweston-*) xargs -0 ldd 2>/dev/null || true; } \
     | awk '/not found/ {bad = 1; print > "/dev/stderr"} $2 == "=>" {print $3} $1 ~ /^\/lib64/ {print $1} END {exit bad}' | LC_ALL=C sort -u | grep -v '^/opt/mesa' > libs
sed 's,^/lib,/usr/lib,' libs | while read -r f; do [ -e "$R$f" ] || install -D -m 755 "$(realpath "$f")" "$R$f"; done
mkdir -p "$R/etc/ld.so.conf.d"; echo /opt/mesa/lib > "$R/etc/ld.so.conf"; echo /$L >> "$R/etc/ld.so.conf"; echo 'root:x:0:0:root:/tmp:/bin/sh' > "$R/etc/passwd"; echo 'root:x:0:' > "$R/etc/group"
ldconfig -r "$R"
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
