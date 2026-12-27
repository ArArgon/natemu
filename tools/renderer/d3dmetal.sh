#!/bin/sh
# Build what Neptune needs for `backend = "d3dmetal"`: Direct3D 10 to 12 through Apple's D3DMetal, which is Intel code and runs under Rosetta.
#   d3dmetal.sh WORK OUT FRAMEWORK
# WORK: a scratch folder; OUT: the folder to make, neptune/d3dmetal of a finished renderer; FRAMEWORK: D3DMetal.framework from Apple's
# Game Porting Toolkit 3.0 or later, which the user downloads. It is copied whole and unchanged. Apple's licence does not let natemu pass it on: OUT
# goes into no shared cache.
# Makes UTM's connector to D3DMetal (neptune.pins) and a virgl_render_server for both processors: an Intel one, of the renderer's own source
# (renderer.pins), joined with the renderer's own. The server starts each guest program's worker as the program needs it: Intel for D3DMetal, Apple
# silicon for Venus.
# Needs git, clang, ninja, pkg-config, python3 3.11 or later, Rosetta. For macOS 26 and later.
set -eu
work=$1 out=$2 framework=$3 signed='-R=identifier "com.apple.D3DMetal" and anchor apple'
v=$(plutil -extract CFBundleShortVersionString raw "$framework/Resources/Info.plist" 2>/dev/null) || { echo "$framework: not Apple's D3DMetal.framework" >&2; exit 1; }
case $v in [012].*) echo "$framework: D3DMetal $v is too old: natemu needs 3.0 or later" >&2; exit 1;; esac
codesign --verify --strict "$signed" "$framework" || { echo "$framework: not Apple's D3DMetal.framework, or changed since Apple signed it: copy it again from Apple's disk image" >&2; exit 1; }
arch -x86_64 /usr/bin/true 2>/dev/null || { echo "D3DMetal needs Rosetta: softwareupdate --install-rosetta" >&2; exit 1; }
. "$(dirname "$0")/common.sh"
. "$here/virglrenderer.sh"
renderer=$(dirname "$(dirname "$out")") own=$renderer/libexec/virgl_render_server
[ -f "$own" ] && [ "$(grep '^virglrenderer ' "$renderer/pins")" = "$(grep '^virglrenderer ' "$pins")" ] ||
  { echo "$renderer: not a renderer of this version, whose render server this needs: build it first" >&2; exit 1; }

python
export MACOSX_DEPLOYMENT_TARGET=26.0
headers="'-stdlib++-isystem', '$(xcrun --show-sdk-path)/usr/include/c++/v1'"      # why: dxmt.sh
cat > "$work/intel.txt" <<END
[binaries]
c = ['clang', '-arch', 'x86_64']
cpp = ['clang++', '-arch', 'x86_64']
objc = ['clang', '-arch', 'x86_64']
objcpp = ['clang++', '-arch', 'x86_64']
ar = 'ar'
strip = 'strip'
pkg-config = 'pkg-config'
[properties]
needs_exe_wrapper = false
pkg_config_libdir = ['$work/prefix/lib/pkgconfig', '/usr/lib/pkgconfig']
[built-in options]
cpp_args = [$headers]
objcpp_args = [$headers]
[host_machine]
system = 'darwin'
subsystem = 'macos'
kernel = 'xnu'
cpu_family = 'x86_64'
cpu = 'x86_64'
endian = 'little'
END
virglrenderer --cross-file "$work/intel.txt"
ninja -C "$work/virgl" -j "$jobs" server/virgl_render_server
fetch d3dmetal-native https://github.com/utmapp/d3dmetal-native.git "$here/neptune.pins"
directx_native d3dmetal-native
meson setup "$work/connector" "$work/src/d3dmetal-native" --cross-file "$work/intel.txt" --buildtype=release --wrap-mode=nodownload -Dtests=disabled \
  -Ddev_framework_path=/nonexistent/D3DMetal
ninja -C "$work/connector" -j "$jobs"

lipo -create "$work/virgl/server/virgl_render_server" "$own" -output "$stage/virgl_render_server"
cp "$work/connector/libd3dmetal-native.dylib" "$stage/"
cp "$work/src/d3dmetal-native/LICENSE" "$stage/licenses/d3dmetal-native"
grep -h '^virglrenderer \|^libepoxy \|^d3dmetal-native ' "$pins" "$here/neptune.pins" > "$stage/pins"
ditto "$framework" "$stage/D3DMetal.framework"      # the connector looks for it beside itself
codesign --verify --strict "$signed" "$stage/D3DMetal.framework"
cd "$stage"; publish virgl_render_server libd3dmetal-native.dylib
