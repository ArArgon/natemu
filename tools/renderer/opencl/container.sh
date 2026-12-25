#!/bin/bash
# container.sh: KosmicKrisp's shader library (OpenCL C in Mesa's src/kosmickrisp/libkk and src/poly/cl), compiled to the C and C++ files the
# driver's build on the Mac takes, so that a Mac needs no LLVM. testkit runs it in the amd64 Debian builder (testkit/inputs.py:mesa_opencl);
# /recipe is this folder, /work holds mesa.tar.gz (the pinned commit) and gets the files. They depend on Mesa's compiler (they hold
# serialized NIR): another Mesa commit needs them made again, which the cache key ensures.
# Packages: Debian's archive at a fixed snapshot.debian.org date; packages.txt pins the list, as in tools/bench/glmark2/container.sh.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
SNAP=20261120T000000Z V=19
KR=/usr/share/keyrings/debian-archive-keyring.gpg
[ -f "$KR" ] || KR=/usr/share/keyrings/debian-archive-keyring.pgp
rm -f /etc/apt/sources.list.d/* /etc/apt/sources.list
echo "deb [signed-by=$KR check-valid-until=no] http://snapshot.debian.org/archive/debian/$SNAP/ trixie main" > /etc/apt/sources.list
apt-get -o Acquire::Retries=5 update -qq
apt-get -o Acquire::Retries=5 install -y -qq --no-install-recommends g++ meson ninja-build pkg-config cmake bison flex python3-mako python3-yaml \
  python3-packaging llvm-$V-dev clang-$V libclang-$V-dev libclang-cpp$V-dev libclc-$V libclc-$V-dev libllvmspirvlib-$V-dev spirv-tools \
  zlib1g-dev libexpat1-dev libdrm-dev libudev-dev glslang-tools >/dev/null
dpkg-query -W -f='${Package} ${Version}\n' | LC_ALL=C sort > /packages.txt
[ -f /recipe/packages.txt ] || { cp /packages.txt /work/; echo 'no packages.txt pins: wrote /work/packages.txt' >&2; exit 1; }
diff /recipe/packages.txt /packages.txt >&2 || { echo 'the installed packages differ from packages.txt (above: < pinned, > installed)' >&2; exit 1; }
export PATH=/usr/lib/llvm-$V/bin:$PATH
mkdir /s; tar -C /s -xzf /work/mesa.tar.gz; rm /work/mesa.tar.gz
(meson setup /b /s --buildtype=release -Dplatforms= -Dvulkan-drivers=kosmickrisp -Dgallium-drivers= -Dopengl=false -Dglx=disabled -Degl=disabled \
   -Dgbm=disabled -Dzstd=disabled -Dllvm=enabled -Dshared-llvm=enabled
 cd /b; F=$(ninja -t targets all | sed -n 's/^\(src\/\(kosmickrisp\/libkk\|poly\/cl\)\/lib[a-z_]*\.\(cpp\|c\|h\|spv\)\): CUSTOM.*/\1/p')
 Y=src/compiler/spirv/vtn_asm.y      # and the one parser of Mesa's that macOS's bison is too old for
 [ -n "$F" ]; ninja -j"$(nproc)" $F $Y.c; cp $F $Y.c $Y.h /work/) > /work/build.log 2>&1 || { tail -n 40 /work/build.log >&2; exit 1; }
