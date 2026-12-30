#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Build the package recipes. CI runs this; the package steps run as root in a
# throwaway container of the distribution and install packages there, so do not
# run them on your own machine.
#
#   packaging/ci-build.sh sources OUT       source and vendor archive of HEAD
#   packaging/ci-build.sh arch IN OUT       release recipe, from those archives
#   packaging/ci-build.sh arch-git IN OUT   development recipe, from this checkout
#   packaging/ci-build.sh arch-ruxoned IN OUT  recipe of ruxoned, from those archives
#   packaging/ci-build.sh arch-pads IN OUT  recipe of ruxone-pads, from those archives
#   packaging/ci-build.sh rpm IN OUT        Fedora or openSUSE, all four packages
#   packaging/ci-build.sh deb IN OUT        Debian or Ubuntu, all three packages
#
# IN and OUT are absolute paths.
set -euo pipefail

usage() { sed -n 's/^#   //p' "$0" >&2; exit 2; }
root=$(cd "$(dirname "$0")/.." && pwd)
what=${1-}
version=$(sed -n 's/^Version: *//p' "$root/packaging/rpm/ruxone-us.spec")
name=ruxone-us-$version
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Look for firmware in every package and copy it to OUT; fail when they are not
# WANT packages. Those with debug symbols are left out; openSUSE's can be empty.
check_packages() {
    local out=$1 want=$2 package n=0; shift 2
    for package in "$@"; do
        [[ -f $package ]] || { echo "FAIL: no package $package" >&2; exit 1; }
        case ${package##*/} in
            *-debug-* | *-debuginfo-* | *-debugsource-* | *-dbgsym_*) continue ;;
        esac
        rm -rf "$work/unpacked"; mkdir "$work/unpacked"
        case $package in
            *.deb) dpkg-deb -x "$package" "$work/unpacked" ;;
            *.rpm) (cd "$work/unpacked" && rpm2cpio "$package" | cpio -idm --quiet) ;;
            *) bsdtar -xf "$package" -C "$work/unpacked" ;;
        esac
        echo "$(basename "$package"):"
        "$root/packaging/check-firmware.sh" "$work/unpacked"
        install -m 0644 "$package" "$out/"
        n=$((n + 1))
    done
    ((n == want)) || { echo "FAIL: $n packages were built, not $want" >&2; exit 1; }
}

sources() {
    local out=$1 tree=$work/$name
    git -C "$root" archive --format=tar --prefix="$name/" HEAD | tar -x -C "$work"
    "$root/packaging/check-firmware.sh" "$tree"
    git -C "$root" archive --format=tar --prefix="$name/" HEAD | gzip -n >"$out/$name.tar.gz"
    cd "$tree"
    mkdir -p .cargo
    cargo vendor --locked vendor >.cargo/config.toml
    "$root/packaging/check-firmware.sh" "$tree/vendor"
    tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
        -cf - vendor .cargo/config.toml | gzip -n >"$out/$name-vendor.tar.gz"
}

arch() {
    local recipe=$1 in=$2 out=$3 build=$work/build i
    mkdir "$build"
    cp "$root/packaging/arch/$recipe/"* "$build/"
    if [[ $recipe != ruxone-us-git ]]; then
        cp "$in/$name.tar.gz" "$build/"
        sed -i "s/REPLACE_WITH_RELEASE_SHA256/$(sha256sum "$in/$name.tar.gz" | cut -d' ' -f1)/" "$build/PKGBUILD"
    fi
    # The recipe's own dependency lists, so that a missing one is noticed.
    # shellcheck disable=SC2016
    mapfile -t packages < <(bash -c '. "$1" && printf "%s\n" "${depends[@]}" "${makedepends[@]}"' _ "$build/PKGBUILD")
    # The receiver firmware is in the AUR only, and nothing here may download
    # it. It is not needed to build, so makepkg skips its own check.
    for i in "${!packages[@]}"; do
        [[ ${packages[i]} != xone-dongle-firmware ]] || unset "packages[i]"
    done
    pacman -Syu --noconfirm --needed base-devel "${packages[@]}"
    # makepkg does not run as root.
    useradd --create-home builder
    chmod 0755 "$work"; chown -R builder "$build"
    # makepkg clones the default branch of a repository its user owns. The
    # mounted checkout belongs to another user, and that of a pull request is
    # on no branch, so give it a copy with HEAD as its only branch.
    if [[ $recipe == ruxone-us-git ]]; then
        local head
        git config --global --add safe.directory '*'
        head=$(git -C "$root" rev-parse HEAD)
        git init --quiet --bare --initial-branch=ci "$work/source.git"
        git -C "$work/source.git" fetch --quiet "$root" "HEAD:refs/heads/ci"
        [[ $(git -C "$work/source.git" rev-parse ci) == "$head" ]]
        chown -R builder "$work/source.git"
    fi
    (cd "$build" && runuser -u builder -- env RUXONE_US_GIT_SOURCE="file://$work/source.git" PKGDEST="$build" makepkg --nodeps --noconfirm)
    check_packages "$out" 1 "$build"/*.pkg.tar.*
}

rpm_package() {
    local in=$1 out=$2 top=$work/rpmbuild
    local spec=$root/packaging/rpm/ruxone-us.spec
    local install
    if command -v zypper >/dev/null; then
        # The image can be newer than the mirrors; then go back to what they have.
        install=(zypper -n install --no-recommends --force-resolution --allow-downgrade)
    else
        # Leave a mirror that is far too slow, instead of waiting for the time limit.
        install=(dnf -y --setopt=minrate=500k --setopt=timeout=15 --setopt=fastestmirror=True install)
    fi
    "${install[@]}" rpm-build cpio systemd-rpm-macros
    mapfile -t packages < <(rpmspec -q --buildrequires "$spec")
    "${install[@]}" "${packages[@]}"
    mkdir -p "$top/SOURCES"
    cp "$in/$name.tar.gz" "$in/$name-vendor.tar.gz" "$top/SOURCES/"
    rpmbuild -ba --define "_topdir $top" "$spec"
    # ruxone-us, ruxoned, ruxone-pads, ruxone-firmware and the source package.
    check_packages "$out" 5 "$top"/RPMS/*/*.rpm "$top"/SRPMS/*.rpm
}

deb_package() {
    local in=$1 out=$2 tree=$work/$name
    tar -xf "$in/$name.tar.gz" -C "$work"
    tar -xf "$in/$name-vendor.tar.gz" -C "$tree"
    cp -R "$tree/packaging/debian" "$tree/debian"
    export DEBIAN_FRONTEND=noninteractive
    apt-get update
    apt-get install -y --no-install-recommends build-essential
    cd "$tree"
    apt-get build-dep -y --no-install-recommends ./
    dpkg-buildpackage -b -us -uc
    # ruxone-us, ruxoned and ruxone-pads.
    check_packages "$out" 3 "$work"/*.deb
}

case $what in
    sources) (($# == 2)) || usage; sources "$2" ;;
    arch) (($# == 3)) || usage; arch ruxone-us "$2" "$3" ;;
    arch-git) (($# == 3)) || usage; arch ruxone-us-git "$2" "$3" ;;
    arch-ruxoned) (($# == 3)) || usage; arch ruxoned "$2" "$3" ;;
    arch-pads) (($# == 3)) || usage; arch ruxone-pads "$2" "$3" ;;
    rpm) (($# == 3)) || usage; rpm_package "$2" "$3" ;;
    deb) (($# == 3)) || usage; deb_package "$2" "$3" ;;
    *) usage ;;
esac
