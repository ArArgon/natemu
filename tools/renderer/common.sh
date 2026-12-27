# What build.sh, kosmickrisp.sh, dxmt.sh and d3dmetal.sh share, and nothing that one of them does without: a change here builds all four again.
# Each sets `work` and `out` from its first two arguments, then reads this file: it makes both absolute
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
python() { # meson and Mesa's Python modules, on PATH
  python3 -m venv "$work/venv"
  "$work/venv/bin/python" -m pip install -q --disable-pip-version-check --only-binary :all: --require-hashes -r "$here/requirements.lock"
  PATH=$work/venv/bin:$PATH; export PATH
}

publish() { # FILE...: signs these (the caller is in $stage), checks that they load no library from this Mac's own folders, and puts stage in out's place
  codesign --force --sign - "$@"
  bad=$(otool -L "$@" | grep '^	' | grep -v '^	/usr/lib/\|^	/System/\|^	@' || true)
  [ -z "$bad" ] || { echo "$out would load libraries from outside: $bad" >&2; exit 1; }
  [ ! -e "$out" ] || mv "$out" "$old"
  mv "$stage" "$out"; rm -rf "$old"
}
