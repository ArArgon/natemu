#!/bin/sh
# Build KosmicKrisp, Mesa's Vulkan driver on Metal, with the Vulkan loader: a renderer's drivers/kosmickrisp and their licences.
#   kosmickrisp.sh WORK OUT OPENCL
# WORK: a scratch folder; OUT: the folder to make; OPENCL: what Mesa's build needs LLVM or a newer bison for, made by opencl/container.sh.
# Sources: the commits in renderer.pins. Mesa's is also third_party's submodule entry, which nothing checks out: this fetches the one commit into WORK.
# Needs git, clang, cmake, ninja, pkg-config, python3 3.11 or later; meson and Mesa's Python modules come from requirements.lock.
# KosmicKrisp needs macOS 26 to build and to run.
set -eu
work=$1 out=$2 opencl=$(cd "$3" && pwd)
. "$(dirname "$0")/common.sh"

grep -qx "mesa $(git -C "$root" rev-parse HEAD:third_party/mesa)" "$pins" || { echo "$pins: its commit of mesa is not third_party/mesa's: change both together" >&2; exit 1; }
python
export MACOSX_DEPLOYMENT_TARGET=26.0 PKG_CONFIG_LIBDIR=/usr/lib/pkgconfig     # nothing of Homebrew's gets linked in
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
cd "$stage"; publish drivers/kosmickrisp/*.dylib
