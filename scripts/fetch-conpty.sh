#!/usr/bin/env bash
# Puts the ConPTY of Microsoft next to the tyttyy.exe of a build (ADR 0006).
#   scripts/fetch-conpty.sh [triple] [profile]
#     triple   x86_64-pc-windows-msvc (default) or aarch64-pc-windows-msvc
#     profile  release (default) or debug
# It writes target/windows/<triple>/<profile>/tyttyy-conpty/<version>/ and keeps the download
# in target/windows/conpty/. third_party/conpty/package has the version and the SHA-256.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

die() {
    echo "error: $*" >&2
    exit 1
}

field() {
    tr -d '\r' <"$ROOT/third_party/conpty/package" | sed -n "s/^$1=//p"
}

# From stdin: sha256sum of Git Bash writes a "\" before the sum when the path has one.
sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum <"$1" | cut -d' ' -f1
    else
        shasum -a 256 <"$1" | cut -d' ' -f1
    fi
}

triple="${1:-x86_64-pc-windows-msvc}"
profile="${2:-release}"
case "$triple" in
    x86_64-*) arch=x64 ;;
    aarch64-*) arch=arm64 ;;
    *) die "there is no ConPTY for $triple" ;;
esac

version=$(field version)
sum=$(field sha256)
[[ -n "$version" && -n "$sum" ]] || die "third_party/conpty/package has no version or SHA-256"

cache="$ROOT/target/windows/conpty"
package="$cache/$version.nupkg"
parent="$ROOT/target/windows/$triple/$profile/tyttyy-conpty"
out="$parent/$version"
mkdir -p "$cache" "$out"

if [[ ! -f "$package" || "$(sha256 "$package")" != "$sum" ]]; then
    name=microsoft.windows.console.conpty
    url="https://api.nuget.org/v3-flatcontainer/$name/$version/$name.$version.nupkg"
    part="$package.part.$$"
    trap 'rm -f "$part"' EXIT
    curl -fsSL --retry 3 -A curl -o "$part" "$url"
    actual=$(sha256 "$part")
    [[ "$actual" == "$sum" ]] || die "$url has the SHA-256 $actual and not $sum"
    mv "$part" "$package"
fi

# The package is a zip file. Git Bash can be without unzip.
extract() {
    if command -v unzip >/dev/null; then
        unzip -p "$package" "$1" >"$2"
    else
        "$(command -v python3 || command -v python)" -I -c \
            'import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]))' \
            "$package" "$1" >"$2"
    fi
}
extract "runtimes/win-$arch/native/conpty.dll" "$out/conpty.dll"
extract "build/native/runtimes/$arch/OpenConsole.exe" "$out/OpenConsole.exe"
cp "$ROOT/third_party/conpty/LICENSE.txt" "$out/LICENSE.txt"

# The build output has only the version that fits the program.
for old in "$parent"/*; do
    [[ "$old" == "$out" ]] || rm -rf "$old"
done
echo "ConPTY $version ($arch): $out"
