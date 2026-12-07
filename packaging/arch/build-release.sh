#!/usr/bin/env bash
# Builds the Arch package and the generic tarball into dist/:
#   dist/psst-egui-<version>-<pkgrel>-x86_64.pkg.tar.zst
#   dist/psst-egui-<version>-linux-x86_64.tar.gz   (same files, for other distros)
#
# Release (default): builds tag v<pkgver> from PKGBUILD, and refuses to if the tag doesn't
# match pkgver / Cargo.toml or differs from the current checkout.
# --worktree: test build of the current working tree, uncommitted and untracked (not ignored)
#             files included, as version <pkgver>+wt.<tree id>. No tag is needed or created.
# --local:    plain makepkg on this machine instead of a clean chroot (devtools' pkgctl build).
set -euo pipefail

usage() { echo "usage: $0 [--worktree] [--local]" >&2; exit 2; }
fail() { echo "error: $*" >&2; exit 1; }

worktree=false
local_build=false
for arg in "$@"; do
    case "$arg" in
        --worktree) worktree=true ;;
        --local) local_build=true ;;
        *) usage ;;
    esac
done

here=$(cd "$(dirname "$0")" && pwd)
root=$(git -C "$here" rev-parse --show-toplevel)
git() { command git -C "$root" "$@"; }
eval "$(grep -E '^(pkgname|pkgver|pkgrel)=' "$here/PKGBUILD")"

# the current checkout as a tree: tracked changes plus untracked files that aren't ignored
index=$(mktemp)
trap 'rm -f -- "$index"' EXIT
cp "$(git rev-parse --absolute-git-dir)/index" "$index"
GIT_INDEX_FILE=$index command git -C "$root" add -A
tree=$(GIT_INDEX_FILE=$index command git -C "$root" write-tree)

if $worktree; then
    version="$pkgver+wt.${tree:0:7}"
    source_ref=$tree
    echo "test build of the working tree as $pkgname $version (not for publishing)"
else
    version=$pkgver
    tag="v$pkgver"
    git rev-parse -q --verify "refs/tags/$tag^{commit}" >/dev/null \
        || fail "tag $tag not found. Commit and tag the release first, or use --worktree to test."
    tag_pkgver=$(git show "$tag:packaging/arch/PKGBUILD" | sed -n 's/^pkgver=//p')
    [[ "$tag_pkgver" == "$pkgver" ]] \
        || fail "tag $tag has pkgver=$tag_pkgver in its PKGBUILD, expected $pkgver."
    cargo_version=$(git show "$tag:psst-egui/Cargo.toml" | sed -n 's/^version = "\(.*\)"/\1/p' | head -1)
    [[ "$cargo_version" == "$pkgver" ]] \
        || fail "tag $tag has version $cargo_version in psst-egui/Cargo.toml, expected $pkgver."
    if [[ "$(git rev-parse "$tag^{tree}")" != "$tree" ]]; then
        echo "error: tag $tag doesn't contain the current checkout; it would build older code. Differences:" >&2
        git diff --stat "$tag" "$tree" >&2
        fail "bump pkgver and tag the new release, or use --worktree to test these changes."
    fi
    source_ref=$tag
fi

# build in a staging copy so a test version never touches the real PKGBUILD; it lives
# outside the repository, so even a local build can't find `.git` (as in the chroot)
staging="${XDG_CACHE_HOME:-$HOME/.cache}/psst-egui-pkgbuild"
mkdir -p "$staging"
cp "$here/psst-egui.desktop" "$here/psst-egui-icon.png" "$staging/"
sed "s/^pkgver=.*/pkgver=$version/" "$here/PKGBUILD" > "$staging/PKGBUILD"
rm -f -- "$staging/$pkgname"-*.tar.gz
git archive --format=tar.gz --prefix="$pkgname-$version/" -o "$staging/$pkgname-$version.tar.gz" "$source_ref"

export PKGDEST="$staging"
pkg="$pkgname-$version-$pkgrel-x86_64.pkg.tar.zst"
rm -f -- "$staging/$pkg"
if $local_build; then
    (cd "$staging" && makepkg -f --noconfirm)
else
    (cd "$staging" && pkgctl build)
fi
[[ -f "$staging/$pkg" ]] || fail "the build finished but $pkg wasn't found in $staging"

mkdir -p "$root/dist"
mv -f -- "$staging/$pkg" "$root/dist/$pkg"
tarball="$pkgname-$version-linux-x86_64.tar.gz"
unpacked=$(mktemp -d)
trap 'rm -f -- "$index"; rm -rf -- "$unpacked"' EXIT
bsdtar -xf "$root/dist/$pkg" -C "$unpacked" usr
tar -C "$unpacked" -czf "$root/dist/$tarball" usr
echo "built: dist/$pkg"
echo "       dist/$tarball"
