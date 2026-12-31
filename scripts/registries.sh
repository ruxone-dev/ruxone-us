#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Tell a package registry that a release is out. The registry then fetches the
# files of the release from GitHub itself; nothing is built or uploaded here.
# release.yml runs this after the release.
#
#   scripts/registries.sh copr PACKAGE VERSION   Fedora COPR, with $COPR_WEBHOOK
#   scripts/registries.sh obs PACKAGE VERSION    openSUSE Build Service, with $OBS_TOKEN
#
# PACKAGE is the name of the repository.
#
# ruxone, ruxone-c, ruxone-us and ruxone-apps have the same copy of this file.
# Its tests are in ruxone-us (scripts/tests/test_registries.py), so change it
# there first. packaging/README.md of ruxone-us says how it is set up.
set -euo pipefail

usage() { sed -n 's/^#   //p' "$0" >&2; exit 2; }
(($# == 3)) || usage
registry=$1 package=$2 version=$3
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || usage

project=home:vectorwpl:ruxone
page=https://build.opensuse.org/package/show/$project/$package
api=${RUXONE_TEST_API:-https://api.opensuse.org}
# How long to look whether the Build Service has the files, in seconds. The job
# in release.yml may take longer than this.
patience=${RUXONE_TEST_PATIENCE:-600}
pause=${RUXONE_TEST_PAUSE:-10}
setup="Run the setup again (packaging/README.md of ruxone-us, \"Package registries\"), then re-run this job."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

say() { # LEVEL TEXT
    echo "::$1 title=$title::$2"
    [[ -z ${GITHUB_STEP_SUMMARY:-} ]] || echo "$title: $2" >>"$GITHUB_STEP_SUMMARY"
}
fail() { say error "$1 The GitHub release is not affected."; exit 1; }
not_set_up() { say notice "The secret $1 is missing, so $package $version was not sent. packaging/README.md of ruxone-us, \"Package registries\", says how to set it up."; exit 0; }

# Send the request that curl's configuration on the standard input describes,
# so that no secret is on a command line, within $1 seconds. Sets $status; the answer is in $work.
request() {
    status=$(curl --silent --show-error --max-time "${1:-60}" --output "$work/answer" --write-out '%{http_code}' --config -) || status=000
}
answer() { head -c 300 "$work/answer" 2>/dev/null | tr '\r\n' '  ' || true; }

copr() {
    title="Fedora COPR"
    # It names a package after its recipe.
    case $package in ruxone | ruxone-c) package+=-dkms ;; esac
    [[ -n ${COPR_WEBHOOK:-} ]] || not_set_up COPR_WEBHOOK
    [[ $COPR_WEBHOOK =~ ^https?://[A-Za-z0-9.:/_-]+/$ ]] ||
        fail "The secret COPR_WEBHOOK is not an address that ends with a slash. $setup"
    # No retry: it could build twice.
    request <<<"url = \"$COPR_WEBHOOK$package/\"
header = \"Content-Type: text/plain\"
data = \"$version\""
    local build
    build=$(tr -d '[:space:]' <"$work/answer" 2>/dev/null || true)
    if [[ $status == 200 && $build =~ ^[0-9]+$ ]]; then
        say notice "$package $version is in the queue, which can take hours: https://copr.fedorainfracloud.org/coprs/build/$build"
        return
    fi
    case $status in
        403) fail "COPR does not accept the address in COPR_WEBHOOK any more. $setup" ;;
        404) fail "COPR does not know the project or the package $package ($(answer)). $setup" ;;
        *) fail "COPR answered $status ($(answer)). If https://copr.fedorainfracloud.org/coprs/vectorwpl/ruxone/builds/ does not show the build all the same, re-run this job." ;;
    esac
}

obs() {
    title="openSUSE Build Service"
    [[ -n ${OBS_TOKEN:-} ]] || not_set_up OBS_TOKEN
    [[ $OBS_TOKEN =~ ^[A-Za-z0-9+/]+$ ]] || fail "The secret OBS_TOKEN is not a token. $setup"
    request <<<"url = \"$api/trigger/runservice\"
request = POST
header = \"Authorization: Token $OBS_TOKEN\""
    case $status in
        200) ;;
        401 | 403) fail "The Build Service does not accept the token ($(answer)). $setup" ;;
        404) fail "The Build Service cannot fetch releases of $package yet, or the package is gone ($(answer)). $setup" ;;
        *) fail "The Build Service answered $status ($(answer)). Re-run this job." ;;
    esac
    # It fetches the files after its answer, so look whether they arrived.
    local code='' seen='' end=$((SECONDS + patience))
    while ((SECONDS < end)); do
        request 20 <<<"url = \"$api/public/source/$project/$package\""
        [[ $status == 200 ]] || { sleep "$pause"; continue; }
        seen=yes
        code=$(sed -n 's/.*<serviceinfo[^>]* code="\([a-z]*\)".*/\1/p' "$work/answer")
        [[ $code != failed ]] ||
            fail "The Build Service could not fetch the files: $(tr '\n' ' ' <"$work/answer" | sed -n 's/.*<error>\(.*\)<\/error>.*/\1/p' | head -c 300). Re-run this job."
        [[ $code == succeeded ]] || { sleep "$pause"; continue; }
        request 20 <<<"url = \"$api/public/source/$project/$package?expand=1\""
        if [[ $status == 200 ]] && grep -qF ":${package}_$version-" "$work/answer"; then
            say notice "$package $version is there and will be built: $page"
            return
        fi
        sleep "$pause"
    done
    if [[ -z $seen ]]; then
        say warning "The Build Service was asked to fetch $package $version, but not whether it did: $page"
        return
    fi
    fail "The Build Service still has no $package $version (last state: ${code:-unknown}). Look at $page and re-run this job, unless there is a newer release: it always fetches the newest."
}

case $registry in
    copr) copr ;;
    obs) obs ;;
    *) usage ;;
esac
