#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Make PACKAGE-build-service.tar from the source archives of a release: what the
# openSUSE Build Service fetches to build the packages for Debian, Ubuntu and
# openSUSE. It holds a Debian source package (.dsc) and, for openSUSE, the spec
# with its archives. The name has no version, so that the address of the newest
# one never changes. Nothing is built. Needs dpkg-dev.
#
#   packaging/build-service.sh PACKAGE IN OUT
#
# PACKAGE is ruxone, ruxone-c, ruxone-us or ruxone-apps, which have the same
# copy of this file; change it in ruxone-us first. IN has what
# "ci-build.sh sources" made. OUT is a folder.
set -euo pipefail

(($# == 3)) || { sed -n 's/^#   //p' "$0" >&2; exit 2; }
package=$1 in=$(realpath "$2") out=$(realpath "$3")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

shopt -s nullglob
archives=()
for file in "$in/$package"-[0-9]*.tar.gz; do
    [[ $file == *-vendor.tar.gz ]] || archives+=("$file")
done
((${#archives[@]} == 1)) || { echo "FAIL: need one source archive of $package in $in" >&2; exit 1; }
name=$(basename "${archives[0]}" .tar.gz)
version=${name#"$package"-}
sources=("$name.tar.gz")
[[ ! -f $in/$name-vendor.tar.gz ]] || sources+=("$name-vendor.tar.gz")

# One archive with the libraries inside, as the build has no network.
for file in "${sources[@]}"; do
    # ruxone-us keeps the libraries' folder at the top of their archive.
    tar -tzf "$in/$file" >"$work/list"
    IFS=/ read -r top _ <"$work/list"
    case $top in
        "$name") tar -xf "$in/$file" -C "$work" ;;
        *) tar -xf "$in/$file" -C "$work/$name" ;;
    esac
done
tree=$work/$name
# ruxone-apps has ruxone-us beside it in its archive.
recipe=$tree
[[ ! -d $tree/$package ]] || recipe=$tree/$package
if [[ -f $recipe/Cargo.lock && ! -d $recipe/vendor ]]; then
    echo "FAIL: $package does not build without the archive of its libraries" >&2
    exit 1
fi
when=$(stat -c %Y "$recipe/README.md")
pack=(tar --sort=name --mtime="@$when" --owner=0 --group=0 --numeric-owner)
"${pack[@]}" -C "$work" -cf - "$name" | gzip -n >"$work/${package}_$version.orig.tar.gz"
cp -R "$recipe/packaging/debian" "$tree/debian"
debian=$(dpkg-parsechangelog -l "$tree/debian/changelog" -S Version)
[[ ${debian%-*} == "$version" ]] || { echo "FAIL: debian/changelog has $debian, the release $version" >&2; exit 1; }
(cd "$work" && dpkg-source --build "$name" >/dev/null)
mkdir "$work/sources"
mv "$work/${package}_"*.{dsc,orig.tar.gz,debian.tar.xz} "$work/sources/"

# DKMS modules have a spec for Fedora only, which COPR builds.
spec=$recipe/packaging/rpm/$package.spec
if [[ -f $spec ]]; then
    cp "$spec" "$work/sources/"
    for file in "${sources[@]}"; do cp "$in/$file" "$work/sources/"; done
fi
"${pack[@]}" -C "$work" -cf "$out/$package-build-service.tar" sources
tar -tf "$out/$package-build-service.tar"
