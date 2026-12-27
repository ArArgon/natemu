#!/bin/sh
# Build the 3D renderer: the folder `engine.renderer` names (crates/host/src/display/venus.rs).
#   build.sh WORK OUT [OPENCL]
# WORK: a scratch folder; OUT: the folder to make; OPENCL: what Mesa's build needs LLVM or a newer bison for, made by opencl/container.sh. Without it only
# the renderer is built, for macOS 15 and with no driver in OUT.
# Sources: the commits in renderer.pins, which natemu has inside and compares with the copy in OUT. For virglrenderer and mesa they are also
# third_party's submodule entries, which nothing checks out: this fetches the one commit into WORK. git checks it against its hash.
# virglrenderer serves Linux, Venera and Neptune with DXMT; dxmt.sh and d3dmetal.sh build the libraries behind Neptune, each into a folder of its own.
# Needs git, clang, cmake, ninja, pkg-config, python3 3.11 or later; meson and Mesa's Python modules come from requirements.lock.
# KosmicKrisp needs macOS 26 to build and to run.
set -eu
work=$1 out=$2 opencl=${3:+$(cd "$3" && pwd)}
. "$(dirname "$0")/common.sh"

python
export MACOSX_DEPLOYMENT_TARGET=$([ "$opencl" ] && echo 26.0 || echo 15.0)
virglrenderer
ninja -C "$work/virgl" -j "$jobs"

if [ "$opencl" ]; then
fetch mesa "$(git config -f "$root/.gitmodules" submodule.third_party/mesa.url)"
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
k=$stage/drivers/kosmickrisp; mkdir -p "$k"
cp "$work/loader/loader/libvulkan.1.dylib" "$k/libvulkan.dylib"
cp "$work/mesa/src/kosmickrisp/vulkan/libvulkan_kosmickrisp.dylib" "$k/"
echo '{"file_format_version": "1.0.1", "ICD": {"library_path": "./libvulkan_kosmickrisp.dylib", "api_version": "1.4.0"}}' > "$k/icd.json"
cp "$work/src/mesa/docs/license.rst" "$stage/licenses/mesa.rst"; cp "$work/src/vulkan-loader/LICENSE.txt" "$stage/licenses/vulkan-loader"
fi

mkdir "$stage/lib" "$stage/libexec"
cp "$work/virgl/server/virgl_render_server" "$stage/libexec/"
cp "$work/virgl/src/libvirglrenderer.1.dylib" "$stage/lib/libvirglrenderer.dylib"
cp "$work/prefix/lib/libepoxy.0.dylib" "$stage/lib/"
cp "$pins" "$stage/pins"
install_name_tool -id @rpath/libepoxy.0.dylib "$stage/lib/libepoxy.0.dylib"
install_name_tool -id @rpath/libvirglrenderer.dylib -change "$work/prefix/lib/libepoxy.0.dylib" @loader_path/libepoxy.0.dylib "$stage/lib/libvirglrenderer.dylib"
cd "$stage"; publish libexec/virgl_render_server lib/*.dylib ${opencl:+drivers/kosmickrisp/*.dylib}
