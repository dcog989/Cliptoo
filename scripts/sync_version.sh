#!/usr/bin/env bash
# Sync the version into every manifest, or with --check verify they already match.
# Called by cog's pre_bump_hooks with the target version, and by the release
# workflow to reject a tag that disagrees with the project version.
set -euo pipefail

usage="usage: sync_version.sh [--check] <version>"
mode=sync
if [ "${1:-}" = "--check" ]; then
    mode=check
    shift
fi
version="${1:?$usage}"

failed=0

verify() {
    if [ "$2" != "$version" ]; then
        printf 'version mismatch: %s has "%s", expected "%s"\n' "$1" "$2" "$version" >&2
        failed=1
    fi
}

# Workspace version lives in the root Cargo.toml; crate manifests use
# `version.workspace = true` so they need no edits.
if [ "$mode" = check ]; then
    verify Cargo.toml "$(sed -n -E 's/^version[[:space:]]*=[[:space:]]*"([^"]*)".*/\1/p' Cargo.toml | head -n 1)"
else
    sed -i "s/^version = \".*\"/version = \"$version\"/" Cargo.toml
fi

# Update both local packages in Cargo.lock.
for pkg in cliptoo cliptoo-core; do
    if [ "$mode" = check ]; then
        verify Cargo.lock "$(awk -v pkg="$pkg" '
            $0 == "name = \"" pkg "\"" { found = 1; next }
            found && /^version = "/ { gsub(/^version = "|"$/, ""); print; exit }
        ' Cargo.lock)"
    else
        sed -i "/^name = \"$pkg\"/{n;s/^version = \".*/version = \"$version\"/}" Cargo.lock
    fi
done

if [ "$mode" = check ]; then
    verify packaging/PKGBUILD "$(sed -n 's/^pkgver=//p' packaging/PKGBUILD | head -n 1)"
else
    sed -i "s/^pkgver=.*/pkgver=$version/" packaging/PKGBUILD
fi

# Gettext header field; no tool reads it, but keep it from drifting.
if [ "$mode" = check ]; then
    verify src/ui/lang/en/LC_MESSAGES/cliptoo.po \
        "$(grep -m1 '^"Project-Id-Version: cliptoo ' src/ui/lang/en/LC_MESSAGES/cliptoo.po | sed -E 's/.*cliptoo ([0-9.]+).*/\1/')"
else
    sed -i "s/^\(\"Project-Id-Version: cliptoo \)[0-9.]*\(\\\\n\"\)/\1$version\2/" \
        src/ui/lang/en/LC_MESSAGES/cliptoo.po
fi

# Keep the local makepkg scratch copy in sync when it exists.
if [ -f .pkg/PKGBUILD ]; then
    if [ "$mode" = check ]; then
        verify .pkg/PKGBUILD "$(sed -n 's/^pkgver=//p' .pkg/PKGBUILD | head -n 1)"
    else
        sed -i "s/^pkgver=.*/pkgver=$version/" .pkg/PKGBUILD
    fi
fi

if [ "$mode" = check ]; then
    if [ "$failed" -ne 0 ]; then
        exit 1
    fi
    echo "versions match $version"
else
    echo "synced version $version"
fi
