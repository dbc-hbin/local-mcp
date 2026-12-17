#!/bin/bash
# Run from any directory. --skip-build requires a current target/release/lmcp.
set -euo pipefail
cd -P -- "$(dirname -- "$0")/.."

die() { echo "package: $*" >&2; exit 1; }
[[ $# == 0 || ( $# == 1 && $1 == --skip-build ) ]] || die "usage: $0 [--skip-build]"
[[ $(uname -sm) == "Darwin arm64" ]] || die "requires native macOS arm64"

export CARGO_TARGET_DIR="$PWD/target"
if [[ $# == 0 ]]; then
    # Keep Rust panic locations and C __FILE__ strings useful without shipping
    # the builder's checkout or registry paths.
    unset CARGO_ENCODED_RUSTFLAGS
    export RUSTFLAGS="--remap-path-prefix=$HOME=/home/build --remap-path-prefix=$PWD=/src"
    export CFLAGS="-ffile-prefix-map=$HOME=/home/build -ffile-prefix-map=$PWD=/src"
    # Only the final executable needs chained fixups. Drop frameworks referenced
    # solely by Objective-C class lookup; capture loads ScreenCaptureKit on demand.
    cargo rustc --release --locked -p lmcp --bin lmcp -- \
        -C link-arg=-Wl,-fixup_chains,-dead_strip_dylibs
fi

out=target/package
mkdir -p "$out"
stage=$(mktemp -d "$out/.lmcp.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
cargo metadata --locked --offline --format-version 1 --filter-platform aarch64-apple-darwin \
    > "$stage/metadata.json"

version=$(/usr/bin/python3 - "$stage/metadata.json" <<'PY'
import json
from pathlib import Path
import shlex
import sys

graph = json.loads(Path(sys.argv[1]).read_text())
package, = [p for p in graph["packages"] if p["id"] in graph["workspace_members"]
            and p["name"] == "lmcp"]
binary = Path("target/release/lmcp").resolve(strict=True)
output, inputs = binary.with_suffix(".d").read_text().split(": ", 1)
if Path(output) != binary:
    sys.exit("Unexpected Cargo release artifact")
sources = [Path("Cargo.toml"), Path("Cargo.lock")]
for member in graph["packages"]:
    if member["id"] in graph["workspace_members"]:
        manifest = Path(member["manifest_path"])
        sources.append(manifest)
        sources.extend((manifest.parent / "src").rglob("*.rs"))
sources.extend(map(Path, shlex.split(inputs)))
mtime = binary.stat().st_mtime_ns
for source in sources:
    if not source.is_file() or source.stat().st_mtime_ns > mtime:
        sys.exit(f"Rebuild lmcp: missing or newer release input {source.name}")
print(package["version"])
PY
)

name="lmcp-$version-aarch64-apple-darwin"
bundle="$stage/$name"
mkdir "$bundle"
install -m 755 target/release/lmcp "$bundle/lmcp"
install -m 644 README.md "$bundle/README.md"
mkdir "$bundle/docs"
install -m 644 docs/design.md "$bundle/docs/design.md"
/usr/bin/python3 scripts/licenses.py < "$stage/metadata.json" > "$bundle/THIRD-PARTY-NOTICES.txt"
{
    printf '\nOMP desktop and PDF adaptations (can1357/oh-my-pi)\n'
    cat crates/desktop/LICENSE
} >> "$bundle/THIRD-PARTY-NOTICES.txt"

bin="$bundle/lmcp"
[[ $(/usr/bin/lipo -archs "$bin") == arm64 ]] || die "unexpected architecture"
/usr/bin/codesign --verify --strict "$bin"
/usr/bin/otool -L "$bin" | /usr/bin/awk '
    NR > 1 && $1 !~ /^\/(usr\/lib|System\/Library)\// { print "Unexpected dependency:", $1; bad=1 }
    END { exit (NR < 2 || bad) }
' || die "expected only macOS system libraries"
if LC_ALL=C /usr/bin/grep -aFq -e "$PWD/" -e "$HOME/" -e '/Users/' \
        -e '/private/var/folders/' -e '/var/folders/' "$bin"; then
    die "private build path in executable; rebuild with path remapping"
else
    [[ $? == 1 ]] || die "could not inspect executable"
fi
[[ $("$bin" --version) == "lmcp $version" ]] || die "unexpected binary version"

archive="$name.tar.gz"
(
    cd "$stage"
    COPYFILE_DISABLE=1 /usr/bin/tar --uid 0 --gid 0 --uname root --gname wheel \
        -czf "$archive" "$name"
    /usr/bin/tar -xOf "$archive" "$name/lmcp" | cmp - "$name/lmcp"
    /usr/bin/shasum -a 256 "$archive" > "$archive.sha256"
    /usr/bin/shasum -a 256 -c "$archive.sha256"
)
mv "$stage/$archive" "$stage/$archive.sha256" "$out/"
printf '%s\n' "$out/$archive" "$out/$archive.sha256"
