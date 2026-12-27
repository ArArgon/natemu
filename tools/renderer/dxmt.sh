#!/bin/sh
# Build DXMT, Direct3D 10 and 11 on Metal: the library that Neptune's render server loads for `backend = "dxmt"`.
#   dxmt.sh WORK OUT LLVM
# WORK: a scratch folder; OUT: the folder to make, a renderer's neptune/dxmt; LLVM: LLVM 15 with its static libraries, such as /opt/homebrew/opt/llvm@15.
# Source: the commit in neptune.pins. It holds its shaders compiled, so that no Xcode is needed. DXMT is LGPL: a library of its own, never linked into natemu.
# Needs git, clang, ninja, pkg-config, python3 3.11 or later. For macOS 26 and later.
set -eu
work=$1 out=$2 llvm=$3
v=$("$llvm/bin/llvm-config" --version) || v=none
case $v in 15.*) ;; *) echo "$llvm: DXMT needs LLVM 15, and this is $v: brew install llvm@15" >&2; exit 1;; esac
. "$(dirname "$0")/common.sh"

fetch dxmt https://github.com/ArArgon/natemu-dxmt.git "$here/neptune.pins"
w=$work/src/dxmt/subprojects/directx-native.wrap      # directx-native at the commit that DXMT's own wrap file names, where meson looks for it
commit dxmt/subprojects/directx-native "$(sed -n 's/^url *= *//p' "$w")" "$(sed -n 's/^revision *= *//p' "$w")"
headers=include/native/directx      # DXMT's one submodule that this build uses
commit "dxmt/$headers" "$(git config -f "$work/src/dxmt/.gitmodules" "submodule.$headers.url")" "$(git -C "$work/src/dxmt" rev-parse "HEAD:$headers")"
python
# An updated Mac can keep older C++ headers that hide the SDK's. Not -nostdinc++ with -isystem: meson drops an -isystem folder that is the compiler's own.
export MACOSX_DEPLOYMENT_TARGET=26.0 CXXFLAGS="-stdlib++-isystem $(xcrun --show-sdk-path)/usr/include/c++/v1"
meson setup "$work/dxmt" "$work/src/dxmt" --buildtype=release --wrap-mode=nodownload -Dnative_llvm_path="$llvm" -Dprebuilt_shaders=true
ninja -C "$work/dxmt" -j "$jobs" src/dxmt-native/libdxmt-native.dylib

cp "$work/dxmt/src/dxmt-native/libdxmt-native.dylib" "$stage/"
for f in LICENSE LICENSE.OLD COPYING.LIB; do cp "$work/src/dxmt/$f" "$stage/licenses/dxmt-$f"; done
cp "$work/src/dxmt/subprojects/directx-native/LICENSE" "$stage/licenses/directx-native"
grep '^dxmt ' "$here/neptune.pins" > "$stage/pins"
cd "$stage"; publish libdxmt-native.dylib
