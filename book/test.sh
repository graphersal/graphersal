#!/bin/sh
# Runs the Rust code blocks of the book (`mdbook test`) against a freshly built graphersal.
# A dedicated target dir holds exactly one graphersal rlib, so the library path is unambiguous.
# Usage: book/test.sh   (env: BOOK_TEST_TARGET_DIR, default target/mdbook-test, git-ignored)
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
dir=${BOOK_TEST_TARGET_DIR:-$root/target/mdbook-test}
cd "$root"
# Drop stale graphersal artifacts (an earlier build with other dependency versions has another hash).
rm -rf "$dir/debug/build/graphersal" "$dir"/debug/.fingerprint/graphersal-* "$dir"/debug/deps/libgraphersal-*
CARGO_TARGET_DIR=$dir cargo build -p graphersal --features script,io,display,serde,persist,gql
# cargo's layout differs: older cargo keeps every artifact in $dir/debug/deps; cargo 1.100's new
# build layout puts each package's artifacts in its own $dir/debug/build/<package>/<hash>/out.
# Find the graphersal rlib in either, and pass every directory that holds an artifact to -L.
if [ -d "$dir/debug/deps" ]; then
  rlibs=$(find "$dir/debug/deps" -name 'libgraphersal-*.rlib')
  libdirs=$dir/debug/deps
else
  rlibs=$(find "$dir/debug/build/graphersal" -name 'libgraphersal-*.rlib' 2>/dev/null)
  libdirs=$(find "$dir/debug/build" -type f \( -name '*.rlib' -o -name '*.rmeta' -o -name '*.dylib' -o -name '*.so' -o -name '*.dll' \) \
    -exec dirname {} \; | sort -u | paste -sd, -)
fi
n=$(printf '%s\n' "$rlibs" | grep -c .) || n=0
if [ "$n" -ne 1 ]; then echo "expected exactly one libgraphersal rlib under $dir/debug, found $n" >&2; exit 1; fi
rlib=$rlibs
# mdbook has no --extern option: a PATH shim passes it to rustdoc so `use graphersal::...` resolves.
shim=$dir/shim
mkdir -p "$shim"
real=$(command -v rustdoc)
printf '#!/bin/sh\nexec "%s" "$@" --extern "graphersal=%s"\n' "$real" "$rlib" > "$shim/rustdoc"
chmod +x "$shim/rustdoc"
PATH=$shim:$PATH exec mdbook test book -L "$libdirs"
