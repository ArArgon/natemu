#!/bin/sh
# Build the 3D renderer: the folder `engine.renderer` names (crates/host/src/display/venus.rs).
#   build.sh WORK OUT [OPENCL]
# WORK: a scratch folder; OUT: the folder to make; OPENCL: what Mesa's build needs LLVM or a newer bison for, made by opencl/container.sh. Without it only
# the renderer is built, for macOS 15 and with no driver in OUT.
# Sources: the commits in renderer.pins, which natemu has inside and compares with the copy in OUT. For virglrenderer and mesa they are also
# third_party's submodule entries, which nothing checks out: this fetches the one commit into WORK. git checks it against its hash.
# Needs git, clang, cmake, ninja, pkg-config, python3 3.11 or later; meson and Mesa's Python modules come from requirements.lock.
# KosmicKrisp needs macOS 26 to build and to run.
set -eu
work=$1 out=$2 opencl=${3:+$(cd "$3" && pwd)}
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd); root=$(CDPATH= cd -- "$here/../.." && pwd); pins=$root/crates/host/src/display/renderer.pins; jobs=${RENDERER_JOBS:-4}
mkdir -p "$work" "$out"; work=$(cd "$work" && pwd); out=$(cd "$out" && pwd)

fetch() { # NAME URL
  commit=$(sed -n "s/^$1 //p" "$pins")
  git init -q "$work/src/$1"
  git -C "$work/src/$1" fetch -q --depth 1 "$2" "$commit"
  git -C "$work/src/$1" -c advice.detachedHead=false checkout -q "$commit"
}
fork() { fetch "$1" "$(git config -f "$root/.gitmodules" "submodule.third_party/$1.url")"; }
for f in virglrenderer mesa; do
  grep -qx "$f $(git -C "$root" rev-parse "HEAD:third_party/$f")" "$pins" || { echo "$pins: its commit of $f is not third_party/$f's: change both together" >&2; exit 1; }
done
fork virglrenderer
fetch libepoxy https://github.com/anholt/libepoxy.git

python3 -m venv "$work/venv"
"$work/venv/bin/python" -m pip install -q --disable-pip-version-check --only-binary :all: --require-hashes -r "$here/requirements.lock"
PATH=$work/venv/bin:$PATH; export PATH
export MACOSX_DEPLOYMENT_TARGET=$([ "$opencl" ] && echo 26.0 || echo 15.0) PKG_CONFIG_LIBDIR="$work/prefix/lib/pkgconfig:/usr/lib/pkgconfig"     # nothing of Homebrew's gets linked in

meson setup "$work/epoxy" "$work/src/libepoxy" --prefix="$work/prefix" --buildtype=release -Dtests=false -Degl=no -Dglx=no -Dx11=false
ninja -C "$work/epoxy" -j "$jobs" install
meson setup "$work/virgl" "$work/src/virglrenderer" --prefix="$work/prefix" --buildtype=debugoptimized --wrap-mode=nodownload -Dvenus=true \
  -Dneptune=false -Dvtest=false -Dtests=false '-Dplatforms=[]' -Dvulkan-dload=true -Drender-server-mode=process -Drender-server-worker=process \
  -Dunstable-apis=true -Dvideo=false
ninja -C "$work/virgl" -j "$jobs"

if [ "$opencl" ]; then
fork mesa
fetch vulkan-headers https://github.com/KhronosGroup/Vulkan-Headers.git     # vulkan-sdk-1.4.370.0
fetch vulkan-loader https://github.com/KhronosGroup/Vulkan-Loader.git       # vulkan-sdk-1.4.370.0
cmake -S "$work/src/vulkan-headers" -B "$work/headers" -G Ninja -DCMAKE_INSTALL_PREFIX="$work/prefix" -DVULKAN_HEADERS_ENABLE_MODULE=OFF
cmake --install "$work/headers"
cmake -S "$work/src/vulkan-loader" -B "$work/loader" -G Ninja -DCMAKE_BUILD_TYPE=Release -DVULKAN_HEADERS_INSTALL_DIR="$work/prefix" -DBUILD_TESTS=OFF
ninja -C "$work/loader" -j "$jobs"

# Mesa's build would run mesa_clc, vtn_bindgen2 and kk_clc, which need LLVM, and bison 3: this stands in for them and hands out what they made.
mkdir "$work/bin"
cat > "$work/bin/mesa_clc" <<EOF
#!/bin/sh
[ "\${1:-}" != --version ] || { echo 'bison (GNU Bison) 3.8.2'; exit; }
dep= outs=
while [ \$# -gt 0 ]; do
  case \$1 in -o) outs=\$2; shift;; --depfile) dep=\$2; shift;; --output=*|--defines=*) outs="\$outs \${1#*=}";; --) break;; *.cpp|*.c|*.h) outs="\$outs \$1";; esac; shift
done
for o in \$outs; do cp "$opencl/\$(basename "\$o")" "\$o" || exit 1; done
[ -z "\$dep" ] || : > "\$dep"
EOF
chmod 755 "$work/bin/mesa_clc"; ln -s mesa_clc "$work/bin/vtn_bindgen2"; ln -s mesa_clc "$work/bin/kk_clc"; ln -s mesa_clc "$work/bin/bison"
PATH=$work/bin:$PATH meson setup "$work/mesa" "$work/src/mesa" --buildtype=release -Db_ndebug=true -Dplatforms=macos -Dvulkan-drivers=kosmickrisp \
  -Dgallium-drivers= -Dopengl=false -Dzstd=disabled -Dllvm=disabled -Dmesa-clc=system -Dprecomp-compiler=system -Dspirv-tools=disabled --prefer-static
PATH=$work/bin:$PATH ninja -C "$work/mesa" -j "$jobs" src/kosmickrisp/vulkan/libvulkan_kosmickrisp.dylib
k=$out/drivers/kosmickrisp; mkdir -p "$k" "$out/licenses"
cp "$work/loader/loader/libvulkan.1.dylib" "$k/libvulkan.dylib"
cp "$work/mesa/src/kosmickrisp/vulkan/libvulkan_kosmickrisp.dylib" "$k/"
echo '{"file_format_version": "1.0.1", "ICD": {"library_path": "./libvulkan_kosmickrisp.dylib", "api_version": "1.4.0"}}' > "$k/icd.json"
cp "$work/src/mesa/docs/license.rst" "$out/licenses/mesa.rst"; cp "$work/src/vulkan-loader/LICENSE.txt" "$out/licenses/vulkan-loader"
fi

mkdir -p "$out/lib" "$out/libexec" "$out/licenses"
cp "$work/virgl/server/virgl_render_server" "$out/libexec/"
cp "$work/virgl/src/libvirglrenderer.1.dylib" "$out/lib/libvirglrenderer.dylib"
cp "$work/prefix/lib/libepoxy.0.dylib" "$out/lib/"
cp "$work/src/virglrenderer/COPYING" "$out/licenses/virglrenderer"; cp "$work/src/libepoxy/COPYING" "$out/licenses/libepoxy"
cp "$pins" "$out/pins"
install_name_tool -id @rpath/libepoxy.0.dylib "$out/lib/libepoxy.0.dylib"
install_name_tool -id @rpath/libvirglrenderer.dylib -change "$work/prefix/lib/libepoxy.0.dylib" @loader_path/libepoxy.0.dylib "$out/lib/libvirglrenderer.dylib"
find "$out" -name '*.dylib' -exec codesign --force --sign - {} +
codesign --force --sign - "$out/libexec/virgl_render_server"
# Nothing may load a library from this Mac's own folders: only the system's and those beside it.
bad=$(find "$out" \( -name '*.dylib' -o -name virgl_render_server \) -exec otool -L {} + | grep '^	' | grep -v '^	/usr/lib/\|^	/System/\|^	@' || true)
[ -z "$bad" ] || { echo "the renderer would load libraries from outside: $bad" >&2; exit 1; }
