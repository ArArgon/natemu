#!/bin/sh
# Build virglrenderer: the library and the render server of the 3D renderer, the folder `engine.renderer` names (crates/host/src/display/venus.rs).
#   build.sh WORK OUT MACOS
# WORK: a scratch folder; OUT: the folder to make; MACOS: the oldest macOS it is for, 15.0 or later.
# testkit/artifacts.py puts the renderer together from this, the Vulkan drivers (kosmickrisp.sh, MoltenVK's release) and renderer.pins.
# Sources: the commits in renderer.pins. virglrenderer's is also third_party's submodule entry, which nothing checks out: this fetches the one commit
# into WORK. git checks it against its hash.
# virglrenderer serves Linux, Venera and Neptune with DXMT; dxmt.sh and d3dmetal.sh build the libraries behind Neptune, each into a folder of its own.
# Needs git, clang, ninja, pkg-config, python3 3.11 or later; meson comes from requirements.lock.
set -eu
work=$1 out=$2 macos=$3
. "$(dirname "$0")/common.sh"
. "$here/virglrenderer.sh"

python
export MACOSX_DEPLOYMENT_TARGET="$macos"
virglrenderer
ninja -C "$work/virgl" -j "$jobs"

mkdir "$stage/lib" "$stage/libexec"
cp "$work/virgl/server/virgl_render_server" "$stage/libexec/"
cp "$work/virgl/src/libvirglrenderer.1.dylib" "$stage/lib/libvirglrenderer.dylib"
cp "$work/prefix/lib/libepoxy.0.dylib" "$stage/lib/"
install_name_tool -id @rpath/libepoxy.0.dylib "$stage/lib/libepoxy.0.dylib"
install_name_tool -id @rpath/libvirglrenderer.dylib -change "$work/prefix/lib/libepoxy.0.dylib" @loader_path/libepoxy.0.dylib "$stage/lib/libvirglrenderer.dylib"
cd "$stage"; publish libexec/virgl_render_server lib/*.dylib
