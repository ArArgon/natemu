#!/bin/bash
# container.sh: the graphics guests' Mesa, 26.3.3 as released: its Venus (Vulkan) and Zink (OpenGL) drivers for Wayland and X programs, under
# /opt/mesa, as /work/mesa.tar.zst. Not Debian's: trixie's 25.0.7 leaves KDE's screen off, and backports' 26.1.6 crashes programs at their
# exit. Every graphics guest takes this one (testkit/inputs.py:guest_mesa), in the amd64 Debian builder; packages.txt pins what it builds with.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
KR=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KR" ] || KR=/usr/share/keyrings/debian-archive-keyring.pgp
rm -f /etc/apt/sources.list.d/* /etc/apt/sources.list
echo "deb [signed-by=$KR check-valid-until=no] http://snapshot.debian.org/archive/debian/20261120T000000Z/ trixie main" > /etc/apt/sources.list
sed 's/^deb /deb-src /' /etc/apt/sources.list >> /etc/apt/sources.list
apt-get -o Acquire::Retries=5 update -qq
apt-get -o Acquire::Retries=5 install -y -qq --no-install-recommends curl ca-certificates xz-utils zstd git libwayland-dev wayland-protocols >/dev/null
apt-get -o Acquire::Retries=5 build-dep -y -qq --no-install-recommends mesa >/dev/null
dpkg-query -W -f='${Package} ${Version}
' | LC_ALL=C sort > /packages.txt
[ -f /recipe/packages.txt ] || { cp /packages.txt /work/; echo "no packages.txt pins: wrote /work/packages.txt" >&2; exit 1; }
diff /recipe/packages.txt /packages.txt >&2 || { echo "the installed packages differ from packages.txt (above: < pinned, > installed)" >&2; exit 1; }
V=26.3.3 SHA=36d5dd6f96244ceb3ab27e93cd20da63c8c57800151d032955d4d7adc81df025
mkdir /s; cd /s; curl -fsSL --retry 5 -o mesa.tar.xz https://archive.mesa3d.org/mesa-$V.tar.xz
echo "$SHA  mesa.tar.xz" | sha256sum -c --quiet -; tar xf mesa.tar.xz; cd mesa-$V
# (Debian's wayland-scanner does not know the attribute `frozen` of the protocol files Mesa downloads; it changes no code.)
(meson setup build --prefix=/opt/mesa --libdir=lib --buildtype=release --strip -Dvulkan-drivers=virtio -Dgallium-drivers=zink -Dplatforms=wayland,x11 \
   -Dllvm=disabled -Dglx=dri -Degl=enabled -Dgbm=enabled -Dglvnd=enabled -Dgles1=disabled -Dgles2=enabled -Dopengl=true -Dvideo-codecs= \
   -Dvalgrind=disabled -Dlibunwind=disabled
 find subprojects/wayland-protocols-* -name '*.xml' -exec sed -i 's/ frozen="true"//' {} +
 ninja -C build -j"$(nproc)" install) > /work/build.log 2>&1 || { tail -n 40 /work/build.log >&2; exit 1; }
rm -rf /opt/mesa/lib/pkgconfig /opt/mesa/include
tar -C / -cf - opt/mesa | zstd -q -T0 -10 -o /work/mesa.tar.zst
