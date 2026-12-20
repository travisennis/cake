#!/bin/sh
set -eu

if [ "$#" -ne 3 ]; then
    echo "usage: $0 <version> <artifacts-dir> <output-dir>" >&2
    exit 2
fi

version=$1
artifacts=$2
out=$3

package() {
    src=$1
    os=$2
    arch=$3
    stage="$out/stage_${os}_${arch}"

    mkdir -p "$stage"
    cp "$artifacts/$src/$src" "$stage/cake"
    chmod 755 "$stage/cake"
    cp LICENSE README.md "$stage/"
    tar -C "$stage" -czf "$out/cake_${version}_${os}_${arch}.tar.gz" \
        cake LICENSE README.md
    rm -rf "$stage"
}

mkdir -p "$out"
package cake-linux-x86_64 linux amd64
package cake-macos-x86_64 darwin amd64
package cake-macos-aarch64 darwin arm64

schema_src=docs/schemas/stream-json-1.schema.json
fixtures_src=docs/schemas/stream-json-1.fixtures
if [ ! -f "$schema_src" ]; then
    echo "missing stream-json schema: $schema_src" >&2
    exit 1
fi
if [ ! -d "$fixtures_src" ]; then
    echo "missing stream-json fixtures: $fixtures_src" >&2
    exit 1
fi
cp "$schema_src" "$out/stream-json-1.schema.json"
tar -C docs/schemas -czf "$out/stream-json-1.fixtures.tar.gz" stream-json-1.fixtures

if command -v sha256sum >/dev/null 2>&1; then
    hash_cmd="sha256sum"
else
    hash_cmd="shasum -a 256"
fi

(
    cd "$out"
    for artifact in *.tar.gz stream-json-1.schema.json; do
        $hash_cmd "$artifact"
    done > checksums.txt
)
