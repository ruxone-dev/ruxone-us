# Distribution packaging

The recipes build three packages. `ruxone-us` is the userspace driver, described first. `ruxoned` is the settings service of the kernel drivers ruxone and ruxone-c, [below](#ruxoned). [`ruxone-pads`](#ruxone-pads) is the service for controllers on a cable and can stand beside either. The RPM recipe builds a fourth one, [`ruxone-firmware`](#ruxone-firmware).

Each `ruxone-us` package stages the same daemon, headset sound program, firmware fetcher and installer, udev rules, systemd units and account, and D-Bus and polkit policies through `make install`.

`Package` on GitHub builds every recipe in a clean container (`packaging/ci-build.sh`) and keeps the packages as downloads of the run for 3 days, for a release, when started by hand and for a pull request that changes packaging files. Before you merge a change to packaging files, `Cargo.lock` or a `Cargo.toml`, run `ruxone-tools/ci/run-local.py ruxone-us package` in the directory above: it does the same on your own machine. The downloads of a run are unsigned test builds, not releases. `packaging/check-firmware.sh` stops a package or source archive that holds Microsoft's firmware.

Each package has the licence texts of the Rust libraries in its programs, in `LICENSES-rust.txt`. `scripts/crate-licenses.py` collects them from the library sources while the package is built. It stops the build if a library brings no text; then add its text as `scripts/crate-licenses/NAME.txt`.

The packages provide the shared name `ruxone-manager1`, which stands for a service that offers `org.ruxone.Manager1`. The packages of ruxone-apps ask for that name instead of one driver. A package manager may then pick `ruxoned` where `ruxone-us` cannot be installed, on a PC that has no kernel driver for it. So both have the same conflicts, and `ruxone-us` requires little that `ruxoned` does not: debconf for the question about the firmware on Debian, and the kernel modules `uinput` and `uhid` on openSUSE. All three, `ruxone-pads` too, provide `ruxone-service`, which stands for any of our services. The PipeWire library for headset sound is only recommended. The Arch package requires it, because pacman asks which of the two to install.

## Making a release

Nothing is published until the maintainer merges a release pull request. The changelog and the release notes come from the commit messages, written by [git-cliff](https://git-cliff.org) ([how to write them](../CONTRIBUTING.md#commit-messages)).

1. On GitHub, run **Actions > Prepare release > Run workflow**. An empty version takes the next one: a `feat` or a breaking change raises the second number, everything else the third. From 1.0, a breaking change raises the first. The first release takes the version in the files.
2. It opens the pull request `chore: release VERSION` with the version in every file that has it and the new section of `CHANGELOG.md`. Press **Approve workflows to run**, so that its checks start, and read the text. Run the workflow again to take in later commits. That overwrites the branch, so correct a wording there last, just before you merge.
3. Merge it. `Release` builds and tests all packages again from the merged commit. The checks run again, too. Only when all are built does it ask for your approval: open the run and press **Review deployments** within 3 days, before the built packages are deleted. Then it makes the tag and the GitHub release with the packages, both source archives and `SHA256SUMS`, and the [package registries](#package-registries) fetch it. A change that was merged after the last run of **Prepare release** is in the release and stands in its notes under "Also in this release", but not in `CHANGELOG.md`. Its number does not change any more, so after a new feature run **Prepare release** again first.

If a build fails, nothing is published. Re-run the failed jobs (after 3 days all jobs, as the packages are deleted then), or merge a fix: each push to `main` tries again until the version has its tag. If GitHub refuses to make the release because a workflow changed, a new push to `main` helps, a re-run does not.

**The first release** also has the text under `## Unreleased` in `CHANGELOG.md`, written by hand for everything before `cliff.toml` was added. Do not add to it: later changes come from the commits. After the first release, `scripts/release.py check` refuses text by hand. Correct old notes on the GitHub release page.

`scripts/release.py changes` shows what the changelog would say about the commits so far. Without the workflow, `scripts/release.py prepare` on a new branch does the same as step 1 (it needs Node.js); open the pull request yourself with that title. This also works where the setting below is off, and the checks start on their own.

| To change | Where |
| --- | --- |
| Which packages are published | `publish` in `scripts/release.toml`. If its package no longer builds, also remove its line in `.github/workflows/package.yml`: every job there has to pass |
| Files with the version, for a new recipe | `[[version]]` in `scripts/release.toml`; `scripts/release.py check` fails when they differ |
| What the changelog shows, and how | `cliff.toml`, the same in all four repositories |

**Set up once:** repository Settings > Actions > General > Workflow permissions: turn on **Allow GitHub Actions to create and approve pull requests**. Under Settings > Environments, make `release` with yourself as required reviewer and only the branch `main`. Without it GitHub makes an environment that asks nobody. No access token or secret is needed for the release itself; the [package registries](#package-registries) have their own.

Before the first release, also turn on Settings > General > Releases > **Enable release immutability**. GitHub then locks the tag and the files of each release and signs a record of them, which `gh release verify vVERSION` checks. Nothing can be added to such a release later. The packages themselves are not signed.

### Package registries

After the release, the job `registries` of `Release` tells two services that it is out. They fetch its files from GitHub themselves, so nothing is uploaded, and the job builds nothing. The same goes for ruxone, ruxone-c and ruxone-apps.

|  | Fedora COPR | openSUSE Build Service |
| --- | --- | --- |
| Packages for | Fedora | Debian, Ubuntu and openSUSE (ruxone: Ubuntu only, as Debian cannot build it; ruxone-c: Debian and Ubuntu) |
| Project | [`vectorwpl/ruxone`](https://copr.fedorainfracloud.org/coprs/vectorwpl/ruxone/) | [`home:vectorwpl:ruxone`](https://build.opensuse.org/project/show/home:vectorwpl:ruxone) |
| What it fetches | the source package (`.src.rpm`) of that version, checked with `SHA256SUMS` | `ruxone-us-build-service.tar` of the newest release, made by `packaging/build-service.sh` |
| How | a script that is stored in the COPR project (source method "Custom") | the services `download_url` and `extract_file` in the package's file `_service` |
| Secret on GitHub | `COPR_WEBHOOK`, an address that can only start builds in this project | `OBS_TOKEN`, which can only make it fetch this one package again |

Neither secret expires. They are in the environment `registries` of each repository, which only the branch `main` can use. While they are missing, the job says so and does nothing.

- **If the job fails,** the release is not affected. The message on the page of the run says what to do; then "Re-run failed jobs" repeats only the one that failed.
- **The job does not wait for the builds,** which can take hours in the queue. Look at the two project pages after a release. A failed build leaves the packages of the last version in place.
- **Setting it up,** or making new secrets, is one script that the maintainer runs. It is not public, as it belongs to these two accounts.

The libraries in `crates/` keep version 0.1.0, because ruxone-apps and ruxone-tools lock it. Only the programs have the release version.

## Source archives

The release has both archives. To make them from a checkout, for a commit of your choice:

```sh
mkdir ../archives
packaging/ci-build.sh sources "$(realpath ../archives)"
```

`ruxone-us-VERSION.tar.gz` holds the source and `ruxone-us-VERSION-vendor.tar.gz` the locked crates and the Cargo configuration for builds without network (RPM and Debian). A distribution can want its own list of their licences too. Firmware is downloaded separately from Microsoft or provided by a distribution firmware package.

## Arch

Copy the release archive beside the release `PKGBUILD`, run `updpkgsums` and build with `makepkg`. The development recipe takes the source from GitHub; for a local checkout, set `RUXONE_US_GIT_SOURCE` to an absolute `file://` URL. Both recipes fetch Cargo dependencies in `prepare()` and build and test with `--frozen`.

Before AUR submission, point the source of the release recipes at the release on GitHub, refresh the release checksum and generate `.SRCINFO` with `makepkg --printsrcinfo`. Run `namcap PKGBUILD` and `namcap` on each built package. Install each in a clean Arch guest with `pacman -U`.

## Fedora COPR and openSUSE OBS

Use the shared `rpm/ruxone-us.spec`, which builds `ruxone-us`, `ruxoned` and `ruxone-firmware`. Place both release archives in the RPM source directory, then run `rpmbuild -ba ruxone-us.spec` in the matching distribution build environment. The openSUSE Build Service gets them [from the release](#package-registries). Use an offline build and preserve the source hashes. The spec selects the distribution's systemd scriptlets.

openSUSE sets no `dist` as Fedora does (`.fc45`), so the spec sets it to `.opensuse`. Otherwise nothing in the name of a downloaded file would say what it is for: `ruxone-us-0.2.0-1.opensuse.x86_64.rpm`. A build service that sets its own keeps it.

**COPR** builds from the source package (`.src.rpm`) that the same recipe makes, one each for ruxone-us, ruxone-apps, ruxone and ruxone-c. The project is [`vectorwpl/ruxone`](https://copr.fedorainfracloud.org/coprs/vectorwpl/ruxone/), for x86_64; [Installing](../docs/install.md#fedora-from-copr) has the commands for users. It was created once, after signing in at [copr.fedorainfracloud.org](https://copr.fedorainfracloud.org/), with the token from [its API page](https://copr.fedorainfracloud.org/api/) in `~/.config/copr`:

```sh
copr-cli create --chroot fedora-44-x86_64 --chroot fedora-45-x86_64 --enable-net off ruxone
```

Each release arrives there [by itself](#package-registries). By hand it is `copr-cli build ruxone` with the address of the `.src.rpm` file on the release page, or **New Build** on the website.

There the recipe leaves `ruxone-firmware` out, because COPR sets the macro `copr_username`; `--without firmware` does the same elsewhere. COPR does not allow packages that download proprietary files while they are built, and Fedora has not been asked about one that does so when it is installed. `ruxone-us` and `ruxoned` from COPR print the command that downloads the firmware after you accepted Microsoft's terms (`sudo ruxone-us-fetch-firmware --accept-terms`), and the desktop app can do it, too. The kernel modules ruxone and ruxone-c have recipes of their own in their repositories.

Whoever has `ruxone-firmware` from another build, for example from a GitHub release, has to remove it before changing to COPR, because it must have the same version as `ruxone-us` or `ruxoned`. Run `sudo dnf remove --no-autoremove ruxone-firmware`, install from COPR, then download the firmware with the command above: removing the package removes the firmware, too.

## Debian and Ubuntu

Use a target with a Rust toolchain compatible with the lockfile. In the extracted source, unpack the dependency archive and copy `packaging/debian` to `debian`. Run `dpkg-buildpackage -b -us -uc` and inspect the resulting package with `lintian`. This draft uses vendored crates for a standalone binary build. Before submitting to Debian, follow the Debian Rust Team's packaging policy for dependencies and write `debian/copyright` in the form it asks for.

## Firmware and first start

The Arch packages of `ruxone-us` depend on `xone-dongle-firmware`, as xone's do. Building it downloads the firmware from Microsoft, and it installs the hash-matched files under `/usr/lib/firmware/` and the text of the terms, without a question. The Debian package `ruxone-us` asks during installation whether you accept Microsoft's terms (debconf, `ruxone-us/accept-firmware-terms`, default no) and then downloads the firmware, unless a file is already there. An administrator who preseeds the answer accepts the terms. On Fedora and openSUSE an installation cannot ask. There the RPM recipe also builds the package `ruxone-firmware`, which `ruxone-us` and `ruxoned` recommend, so it is installed by default. See [below](#ruxone-firmware). To download the firmware later, use the included helper. After reading the [Microsoft Terms of Use](https://www.microsoft.com/en-us/legal/terms-of-use), read `ruxone-us-fetch-firmware --help` and run

```sh
sudo ruxone-us-fetch-firmware --accept-terms
```

See the driver's [receiver ownership instructions](../docs/install.md#other-drivers) before using the adapter. No package switches another driver off. A new installation of `ruxone-us` prints how to switch off Linux's Wi-Fi driver `mt76x2u`, unless that is done already (`service-setup`); an upgrade does not. When `dnf` or `zypper` replaces xone in the same step, xone's own setting for `mt76x2u` may still be there at that moment and goes with it afterwards, so the hint can be missing. The installation loads `uinput` and `uhid`, applies the device rules and starts the service if the adapter is plugged in; no reboot is needed, unless a [kernel driver](../docs/install.md#other-drivers) has the receiver. In virtual machines the service started when a simulated receiver was plugged in after the installation, on Fedora 45, Ubuntu 26.04, Arch and openSUSE Tumbleweed (2026-12-26). Installing `ruxone-us` with the adapter already in was tried only in containers with stand-ins for udev; `ruxoned` was also tried in a Fedora VM with a simulated receiver. With a real receiver the Arch packages of both ran on one PC, and the packages of `ruxoned` for Fedora, Arch and Ubuntu 26.10 on one laptop (2026-12-26 to 28). Later udev starts the service when it enumerates the adapter. Check `systemctl status ruxone-us.service` and `journalctl -u ruxone-us.service`.

An upgrade never restarts the daemon, because that would take the gamepad away from a game. The Debian packages say so to `needrestart` too, which Ubuntu Server has by default and which restarts services after an upgrade (`/etc/needrestart/conf.d/`). Restart a running daemon with `sudo systemctl try-restart ruxone-us.service` when you can interrupt controller input. New device rules apply after a replug or a reboot. If moving from a manually fetched image to a firmware package, move the unowned file out of `/usr/lib/firmware/` when installing the firmware package reports a file conflict.

### ruxone-firmware

**Installing this package downloads Microsoft's firmware for your receiver from Microsoft's Windows Update server (`catalog.s.download.windowsupdate.com`), without asking.** `ruxone-us` and `ruxoned` recommend it, so on Fedora and openSUSE installing one of them does this too. The package itself holds no firmware. The addresses are in [`digests.txt`](../crates/firmware/digests.txt). It works as `xone-dongle-firmware` does on Arch, and openSUSE's `fetchmsttfonts` does for Microsoft's fonts. Its description names Microsoft's terms. Someone who does not accept them installs the others without it (`dnf install --setopt=install_weak_deps=False` or `zypper install --no-recommends`), also when changing between `ruxone-us` and `ruxoned`.

- **When:** at installation for a receiver that is plugged in, otherwise when one is first plugged in or found at boot. Only for the receivers that are there, and only if the file is missing.
- **How:** `ruxone-firmware-download@PID.service`, with the same steps, hash check and sandbox as the [download from the app](../docs/dbus.md#installing-firmware). The scriptlets only start it, because a package manager can run without a network, and a failed download must not fail an installation. Without a network it tries again for about two and a half hours, and at the next boot. See `journalctl -u 'ruxone-firmware-download@*'`.
- **Other drivers:** it needs no driver, and all of them look for the same files. The RPM packages of ruxone and ruxone-c should recommend it too.
- **Removal** deletes the firmware, also a file that was there before. An upgrade keeps it.
- **Image-based systems** such as Fedora Silverblue cannot store the file under `/usr`; the unit does nothing there.

## ruxoned

The kernel drivers work without it. With it the status and settings apps work too: names, tuning, profiles and button maps. On Debian, Fedora and openSUSE the `ruxone-us` recipe builds it as a second package. Arch has a recipe of its own, `arch/ruxoned`, which needs neither clang nor PipeWire; it uses the same source archive.

- **Files:** `make install-ruxoned`: the program, its unit, both udev rules, and what it shares with `ruxone-us`, namely the `ruxone-us` account and its access to `/dev/uinput`, the D-Bus and polkit policies, the firmware download and `service-setup`.
- **Relations:** it provides `ruxone-manager1` and conflicts with `ruxone-us`, and with xone as `ruxone-us` does. The packages of the kernel drivers recommend it. It does not depend on one of them, so that it can serve a module installed from source.
- **Installing** runs `service-setup install ruxoned`, which works with a receiver and controllers that are there already. **Upgrading** leaves the running service alone; `sudo systemctl try-restart ruxoned.service` changes to the new version. **Removing** stops it, and the kernel's own gamepads are public again. On Fedora `dnf remove ruxoned` also removes `ruxone-firmware`, and with it the firmware that the kernel driver needs, if that package came along with `ruxoned`. `sudo dnf remove --no-autoremove ruxoned` keeps it.
- **Settings** in `/var/lib/ruxone-us` stay when a package is removed or replaced by the other one.
- **Firmware:** on Fedora and openSUSE it recommends [`ruxone-firmware`](#ruxone-firmware), as `ruxone-us` does. Elsewhere the packages of the kernel drivers bring the firmware or ask for it, not this one.
- **SELinux:** in a Fedora 45 VM the packages were installed, upgraded, exchanged and removed with SELinux enforcing, with ruxone-c and a simulated receiver, and everything worked. The audit log then shows `nnp_transition` denials for `udevadm`. They are harmless: it runs without changing its domain.

## ruxone-pads

Names, tuning, profiles and button maps for controllers that the kernel's driver xpad runs. On Debian, Fedora and openSUSE the `ruxone-us` recipe builds it, Arch has `arch/ruxone-pads`.

- **Files:** `make install-pads`. No file is in another package of ours: it brings the same account and access to `/dev/uinput` under names of its own, so that nothing changes in the packages that people have.
- **Relations:** no conflict with `ruxone-us`, `ruxoned` or xone. But it refuses a `ruxone-us` or `ruxoned` that is older than itself, because releases up to 0.2.2 write the shared settings files from memory, and older ones take the access to `/dev/uinput` away when they are removed. It also refuses apps up to 0.2.0, which do not know its bus name. It provides `ruxone-service` and not `ruxone-manager1`: it does nothing for a receiver, so it must not satisfy a package that needs a driver for one.
- **With an older `ruxone-us` or `ruxoned` installed,** give the package manager the new files of both at once. With only `ruxone-pads`, pacman and dnf stop, but apt offers to remove the older package.
- **Installing** runs `service-setup install ruxone-pads`, which works with controllers that are plugged in already. **Upgrading** leaves the running service alone; `sudo systemctl try-restart ruxone-pads.service` changes to the new version. **Removing** stops it, and the drivers' own gamepads are public again. Settings stay.
