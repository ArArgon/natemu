#!/bin/sh
# Build the native macOS FEXCore compiler subset (static library, fexc CLI, smoke check).
#   build.sh BUILD_DIR
# Source: the FEX submodule third_party/FEX, pinned to a commit of the fork https://github.com/ArArgon/natemu-fex (branch
# `natemu`: upstream 48d71752 plus the patch series, one commit per patch) plus the externals the build uses (fmt, xxhash,
# unordered_dense). BUILD_DIR/src is a scratch git worktree of the submodule at the pin (never committed), BUILD_DIR/obj
# the CMake/Ninja build. Existing BUILD_DIRs update incrementally in place when the pin or tools/fexc sources change.
# third_party/FEX itself is never modified.
set -eu
build=$1
case $build in /*) ;; *) build=$PWD/$build ;; esac   # git -C below would resolve a relative path inside the submodule
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)
fex=$root/third_party/FEX
pin=99a9671b91b087231921324d457140891de1ebd7   # == third_party/FEX gitlink: Stage 2 Variant C region lowering, FexcGuestBase, and selective canonical stops on e744e69 (DecodeSinglePageOffset on f2a34690)
# FEXC_PIN and FEXC_TOOLS (testkit's fexc_at): another revision's compiler, from its FEX pin and a copy of its tools/fexc;
# the pin is then not this checkout's gitlink, and that copy's smoke check (which reads the checkout around it) is not run.
other=${FEXC_PIN:+1}
pin=${FEXC_PIN:-$pin}
tools=$here
[ -z "$other" ] || tools=${FEXC_TOOLS:?FEXC_PIN needs FEXC_TOOLS}
externals="fmt xxhash unordered_dense"
# A symlinked third_party/FEX (a git worktree sharing the main checkout's initialised submodule) is used as it is: git refuses to
# update a submodule path that is a symlink. The pin check below still applies.
# So is a third_party/FEX that is a linked git worktree of the main checkout's submodule (its git dir is not the
# submodule's common one): `git submodule update` there would rewrite the shared module's core.worktree to this checkout
# and break the main checkout's FEX. The externals then come from the submodule's own module stores (below).
linked=
[ -L "$root/third_party/FEX" ] || [ "$(cd "$fex" 2>/dev/null && git rev-parse --absolute-git-dir 2>/dev/null)" = "$(cd "$fex" 2>/dev/null && cd "$(git rev-parse --git-common-dir 2>/dev/null)" 2>/dev/null && pwd -P)" ] || linked=1
if [ ! -L "$root/third_party/FEX" ] && [ -z "$linked" ]; then
  need_fex_update=
  if [ ! -e "$fex/.git" ]; then
    need_fex_update=1
  elif [ -z "$other" ] && [ "$(git -C "$fex" rev-parse HEAD 2>/dev/null || true)" != "$pin" ]; then
    need_fex_update=1
  elif ! git -C "$fex" cat-file -e "$pin^{commit}" 2>/dev/null; then
    need_fex_update=1
  fi
  if [ -n "$need_fex_update" ]; then
    if [ -e "$fex/.git" ] && [ -n "$(git -C "$fex" status --porcelain 2>/dev/null)" ]; then
      echo "third_party/FEX has uncommitted changes; commit or stash them before rebuilding fexc" >&2
      exit 1
    fi
    git -C "$root" submodule update --init --depth 1 third_party/FEX
  fi
  for e in $externals; do
    extrev=$(git -C "$fex" rev-parse "$pin:External/$e")
    if [ ! -e "$fex/External/$e/.git" ] || ! git -C "$fex/External/$e" cat-file -e "$extrev^{commit}" 2>/dev/null; then
      git -C "$fex" submodule update --init --depth 1 "External/$e"
    fi
  done
fi
# A shared checkout may sit on another branch: the pin only has to exist in it (the build is a detached worktree at the pin).
{ [ -L "$root/third_party/FEX" ] || [ -n "$other" ] || [ "$(git -C "$fex" rev-parse HEAD)" = "$pin" ]; } && git -C "$fex" cat-file -e "$pin^{commit}" ||
  { echo "third_party/FEX is not at the pinned commit $pin" >&2; exit 1; }
# The pin is the superproject's gitlink (a bump of one without the other would build a compiler the tree does not name).
[ -n "$other" ] || [ "$(git -C "$root" rev-parse HEAD:third_party/FEX)" = "$pin" ] || { echo "pin $pin is not the committed gitlink of third_party/FEX" >&2; exit 1; }

extract_external() {
  e=$1
  extrev=$(git -C "$fex" rev-parse "$pin:External/$e")
  if [ ! -f "$build/.ext-$e" ] || [ "$(cat "$build/.ext-$e" 2>/dev/null || true)" != "$extrev" ] || [ ! -d "$build/src/External/$e" ]; then
    rm -rf "$build/src/External/$e"
    mkdir -p "$build/src/External/$e"
    if [ -n "$linked" ]; then
      extgit="--git-dir=$(cd "$fex" && cd "$(git rev-parse --git-common-dir)" && pwd -P)/modules/External/$e"
    else
      extgit="-C $fex/External/$e"
    fi
    git $extgit archive "$extrev" | tar x -C "$build/src/External/$e"   # as the pin records it
    printf '%s\n' "$extrev" > "$build/.ext-$e"
  fi
}

init_worktree() {
  rm -rf "$build/src" "$build/.pin" "$build"/.ext-*
  git -C "$fex" worktree prune
  git -C "$fex" worktree add -q --detach "$build/src" "$pin"
  for e in $externals; do
    extract_external "$e"
  done
  printf '%s\n' "$pin" > "$build/.pin"
}

if [ ! -d "$build" ]; then
  mkdir -p "$build"
  init_worktree
elif git -C "$build/src" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  saved_pin=$(cat "$build/.pin" 2>/dev/null || true)
  if [ "$saved_pin" != "$pin" ]; then
    git -C "$build/src" checkout -q --detach -f "$pin"
    for e in $externals; do
      extract_external "$e"
    done
    printf '%s\n' "$pin" > "$build/.pin"
  fi
elif [ ! -d "$build/src" ] && [ ! -d "$build/obj" ] && [ ! -f "$build/.pin" ] && [ -n "$(ls -A "$build" 2>/dev/null)" ]; then
  echo "$build exists and is not a fexc build directory" >&2
  exit 1
else
  init_worktree
fi

cmake_bin=$(command -v cmake)
ninja_bin=$(command -v ninja)
if [ -x /opt/homebrew/bin/cmake ] && ! file -b "$cmake_bin" 2>/dev/null | grep -q arm64; then
  cmake_bin=/opt/homebrew/bin/cmake
fi
if [ -x /opt/homebrew/bin/ninja ] && ! file -b "$ninja_bin" 2>/dev/null | grep -q arm64; then
  ninja_bin=/opt/homebrew/bin/ninja
fi

saved_tools=$(cat "$build/.tools" 2>/dev/null || true)
if [ "$saved_tools" != "$tools" ] && [ -d "$build/obj" ]; then
  rm -rf "$build/obj"
fi
if [ ! -f "$build/obj/build.ninja" ]; then
  "$cmake_bin" -S "$tools" -B "$build/obj" -G Ninja -DFEXC_SRC="$build/src" -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++ -DCMAKE_MAKE_PROGRAM="$ninja_bin"
  printf '%s\n' "$tools" > "$build/.tools"
fi
jobs=${FEXC_JOBS:-4}
"$cmake_bin" --build "$build/obj" --parallel "$jobs"

if [ -n "$other" ]; then
  smoke_hash=other
else
  smoke_hash=$(shasum -a 256 "$here/smoke.py" | awk '{print $1}')
fi
verify_sig=$(shasum -a 256 "$build/obj/fexc" "$build/obj/fexc_linktest" | awk '{print $1}' | tr '\n' ':')$smoke_hash
if [ "$(cat "$build/.verified" 2>/dev/null || true)" != "$verify_sig" ]; then
  "$build/obj/fexc_linktest" --init
  [ -n "$other" ] || python3 "$here/smoke.py" "$build/obj/fexc" "$build/smoke"
  printf '%s\n' "$verify_sig" > "$build/.verified"
fi
