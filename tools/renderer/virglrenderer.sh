# How build.sh and d3dmetal.sh build virglrenderer. Read after common.sh.
directx_native() { # NAME: directx-native at the commit that source's own wrap file names, where meson looks for it
  w=$work/src/$1/subprojects/directx-native.wrap
  commit "$1/subprojects/directx-native" "$(sed -n 's/^url *= *//p' "$w")" "$(sed -n 's/^revision *= *//p' "$w")"
}
virglrenderer() { # [MESON OPTION...]: libepoxy into $work/prefix, virglrenderer into $work/virgl
  grep -qx "virglrenderer $(git -C "$root" rev-parse HEAD:third_party/virglrenderer)" "$pins" ||
    { echo "$pins: its commit of virglrenderer is not third_party/virglrenderer's: change both together" >&2; exit 1; }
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
