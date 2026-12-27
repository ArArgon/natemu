# What build.sh, dxmt.sh and d3dmetal.sh share. Each sets `work` and `out` from its first two arguments, then reads this file: it makes both absolute
# and gives `stage`, the new folder. `publish` puts it in out's place at the very end, so a build that fails leaves the folder that was there.
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd); root=$(CDPATH= cd -- "$here/../.." && pwd); pins=$root/crates/host/src/display/renderer.pins; jobs=${RENDERER_JOBS:-4}
mkdir -p "$work" "$(dirname "$out")"; work=$(cd "$work" && pwd); out=$(cd "$(dirname "$out")" && pwd)/$(basename "$out")
stage=$out.new.$$ old=$out.old.$$
trap 'rm -rf "$stage"; [ ! -e "$old" ] || [ -e "$out" ] || mv "$old" "$out"' EXIT
mkdir -p "$stage/licenses"

commit() { # NAME URL COMMIT: without a whole commit git would take the newest there is
  [ ${#3} = 40 ] || { echo "$1: no full commit in its pins or wrap file: '$3'" >&2; exit 1; }
  git init -q "$work/src/$1"; git -C "$work/src/$1" fetch -q --depth 1 "$2" "$3"; git -C "$work/src/$1" -c advice.detachedHead=false checkout -q "$3"
}
fetch() { commit "$1" "$2" "$(sed -n "s/^$1 //p" "${3:-$pins}")"; }     # NAME URL [PINS]
directx_native() { # NAME: directx-native at the commit that source's own wrap file names, where meson looks for it
  w=$work/src/$1/subprojects/directx-native.wrap
  commit "$1/subprojects/directx-native" "$(sed -n 's/^url *= *//p' "$w")" "$(sed -n 's/^revision *= *//p' "$w")"
}
python() { # meson and Mesa's Python modules, on PATH
  python3 -m venv "$work/venv"
  "$work/venv/bin/python" -m pip install -q --disable-pip-version-check --only-binary :all: --require-hashes -r "$here/requirements.lock"
  PATH=$work/venv/bin:$PATH; export PATH
}
virglrenderer() { # [MESON OPTION...]: libepoxy into $work/prefix, virglrenderer into $work/virgl
  for f in virglrenderer mesa; do
    grep -qx "$f $(git -C "$root" rev-parse "HEAD:third_party/$f")" "$pins" || { echo "$pins: its commit of $f is not third_party/$f's: change both together" >&2; exit 1; }
  done
  fetch virglrenderer "$(git config -f "$root/.gitmodules" submodule.third_party/virglrenderer.url)"
  directx_native virglrenderer
  fetch libepoxy https://github.com/anholt/libepoxy.git
  export PKG_CONFIG_LIBDIR="$work/prefix/lib/pkgconfig:/usr/lib/pkgconfig"     # nothing of Homebrew's gets linked in
  meson setup "$work/epoxy" "$work/src/libepoxy" --prefix="$work/prefix" --buildtype=release -Dtests=false -Degl=no -Dglx=no -Dx11=false "$@"
  ninja -C "$work/epoxy" -j "$jobs" install
  meson setup "$work/virgl" "$work/src/virglrenderer" --prefix="$work/prefix" --buildtype=debugoptimized --wrap-mode=nodownload -Dvenus=true \
    -Dneptune=true -Dvtest=false -Dtests=false '-Dplatforms=[]' -Dvulkan-dload=true -Drender-server-mode=process -Drender-server-worker=process \
    -Dunstable-apis=true -Dvideo=false "$@"
  cp "$work/src/virglrenderer/COPYING" "$stage/licenses/virglrenderer"; cp "$work/src/libepoxy/COPYING" "$stage/licenses/libepoxy"
  cp "$work/src/virglrenderer/subprojects/directx-native/LICENSE" "$stage/licenses/directx-native"
}
cxx_headers() { # sets `cxx` to the flags for the SDK's C++ headers, else the compiler's: an updated Mac can keep older or half-empty ones that hide the SDK's
  sdk=$(xcrun --show-sdk-path); tools=$(dirname "$(dirname "$(xcrun -f clang)")")
  for d in "$sdk/usr" "$(xcrun --sdk macosx --show-sdk-path)/usr" "$tools"; do
    [ ! -e "$d/include/c++/v1/cstdint" ] || { cxx="-nostdinc++ -isystem $d/include/c++/v1"; return; }
  done
  echo "Apple's C++ headers are missing: no include/c++/v1/cstdint in $sdk/usr or $tools. Reinstall the command line tools, or choose others with xcode-select." >&2; exit 1
}

publish() { # FILE...: signs these (the caller is in $stage), checks that they load no library from this Mac's own folders, and puts stage in out's place
  codesign --force --sign - "$@"
  bad=$(otool -L "$@" | grep '^	' | grep -v '^	/usr/lib/\|^	/System/\|^	@' || true)
  [ -z "$bad" ] || { echo "$out would load libraries from outside: $bad" >&2; exit 1; }
  [ ! -e "$out" ] || mv "$out" "$old"
  mv "$stage" "$out"; rm -rf "$old"
}
