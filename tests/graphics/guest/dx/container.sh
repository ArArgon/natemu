#!/bin/bash
# container.sh: DXVK's native Linux build (Direct3D 11 on Vulkan) and dx-test.cpp for graphics/dx, as an archive that the kernel unpacks over
# graphics/vulkan's guest: its /venus-test runs dx-test. testkit runs it in the amd64 Debian builder (testkit/inputs.py:graphics_overlay); packages.txt
# pins the packages. vkd3d's compiler only turns shaders.hlsl into DXBC here and is not in the archive.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
KR=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KR" ] || KR=/usr/share/keyrings/debian-archive-keyring.pgp
rm -f /etc/apt/sources.list.d/* /etc/apt/sources.list
echo "deb [signed-by=$KR check-valid-until=no] http://snapshot.debian.org/archive/debian/20261120T000000Z/ trixie main" > /etc/apt/sources.list
apt-get -o Acquire::Retries=5 update -qq
apt-get -o Acquire::Retries=5 install -y -qq --no-install-recommends git ca-certificates curl gcc g++ make meson ninja-build glslang-tools libsdl2-dev libvulkan-dev \
  pkgconf python3 spirv-headers bison flex perl libjson-perl libxml-libxml-perl xz-utils zstd cpio mesa-vulkan-drivers >/dev/null
dpkg-query -W -f='${Package} ${Version}
' | LC_ALL=C sort > /packages.txt
[ -f /recipe/packages.txt ] || { cp /packages.txt /work/; echo "no packages.txt pins: wrote /work/packages.txt" >&2; exit 1; }
diff /recipe/packages.txt /packages.txt >&2 || { echo "the installed packages differ from packages.txt (above: < pinned, > installed)" >&2; exit 1; }
DXVK_TAG=v3.2.1 DXVK=83247ae03db742faee609d31619a86dcdbfe0a3e
VKD3D=vkd3d-2.2 VKD3D_SHA=6f8cdbfc52e36eb74ab6aff42b1e958c3d9af912ab8f23d16d63711f2bab051b
mkdir /s; cd /s; curl -fsSL --retry 5 -o vkd3d.tar.xz https://dl.winehq.org/vkd3d/source/$VKD3D.tar.xz; echo "$VKD3D_SHA  vkd3d.tar.xz" | sha256sum -c --quiet -
tar xf vkd3d.tar.xz
{ (cd $VKD3D; ./configure --disable-doxygen-doc --disable-tests --prefix=/opt/vkd3d; make -j"$(nproc)" install)
  git clone -q --depth 1 --branch $DXVK_TAG --recursive --shallow-submodules https://github.com/doitsujin/dxvk; [ "$(git -C dxvk rev-parse HEAD)" = $DXVK ]
  meson setup dxvk/build dxvk --buildtype=release --strip --prefix=/opt/dxvk --libdir=lib -Dnative_{glfw,xcb,wayland,sdl3}=disabled -Dnative_sdl2=enabled -Denable_d3d{8,9}=false
  ninja -C dxvk/build -j"$(nproc)" install; } > /work/build.log 2>&1 || { tail -n 40 /work/build.log >&2; exit 1; }
for e in vs:vs_5_0 ps:ps_5_0 cs:cs_5_0; do /opt/vkd3d/bin/vkd3d-compiler -x hlsl -b dxbc-tpf -p ${e#*:} -e ${e%:*} -o ${e%:*}.dxbc /recipe/shaders.hlsl; done
python3 -I - > shaders.h <<'P'
for n in "vs", "ps", "cs": print("static const unsigned char %s_dxbc[] = {%s};" % (n, ",".join(map(str, open(n + ".dxbc", "rb").read()))))
P
R=/root/fs; D=$R/opt/dxvk; mkdir -p $D; install -m 755 /recipe/venus-test $R/venus-test; cp -a /opt/dxvk/lib/libdxvk_{dxgi,d3d11}.so* $D/
export PKG_CONFIG_PATH=/opt/dxvk/lib/pkgconfig
g++ -std=c++17 -O1 -s -I. $(pkg-config --cflags dxvk-d3d11 dxvk-dxgi) -o $D/dx-test /recipe/dx-test.cpp -L$D -ldxvk_d3d11 -ldxvk_dxgi
gcc -shared -fPIC -O1 -s $(pkg-config --cflags sdl2) -Wl,-soname,libSDL2-2.0.so.0 -o $D/libSDL2-2.0.so.0 /recipe/sdl2-stub.c
export LD_LIBRARY_PATH=$D
ldd $D/dx-test $D/*.so | awk '/not found/ {bad = 1; print > "/dev/stderr"} $2 == "=>" && $3 !~ /^\/root/ {print $3} END {exit bad}' | sort -u | while read -r f; do cp "$(realpath "$f")" $D/"$(basename "$f")"; done
# The program is right on a Vulkan driver other than ours: Mesa's on the CPU
DXVK_WSI_DRIVER=SDL2 VK_DRIVER_FILES=$(ls /usr/share/vulkan/icd.d/lvp_icd*.json) timeout 120 $D/dx-test > /work/lavapipe.log 2>&1 || { cat /work/lavapipe.log >&2; exit 1; }
unset LD_LIBRARY_PATH; find $R -exec touch -h -d @0 {} +
(cd $R && find . -mindepth 1 -printf '%P\n' | LC_ALL=C sort | cpio -o -H newc --reproducible -R 0:0 --quiet) | zstd -q -T0 -15 -o /work/dx.cpio.zst
truncate -s %4 /work/dx.cpio.zst
