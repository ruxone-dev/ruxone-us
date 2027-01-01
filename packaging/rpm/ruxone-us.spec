# SPDX-License-Identifier: GPL-2.0-or-later
# Headset sound runs only where PipeWire does, so its library is recommended
# and not required. Otherwise ruxone-us could be the one that does not fit when
# the apps ask for either service, and they would get ruxoned instead.
%global __requires_exclude ^libpipewire-0\\.3\\.so
# ruxone-firmware downloads Microsoft's firmware when it is installed. Copr does
# not allow packages that download proprietary files while they are built, and
# it has not been asked about this one, so it is left out there.
%if 0%{?copr_username:1}
%bcond firmware 0
%else
%bcond firmware 1
%endif
# openSUSE sets no dist, and its packages would not say what they are for.
%if 0%{?suse_version}
%{!?dist:%global dist .opensuse}
%endif
Name:           ruxone-us
Version:        0.4.0
Release:        1%{?dist}
Summary:        Userspace driver for the Xbox Wireless Adapter
License:        GPL-2.0-or-later
URL:            https://github.com/ruxone-dev/ruxone-us
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.gz

BuildRequires:  cargo
BuildRequires:  clang
BuildRequires:  clang-devel
BuildRequires:  gcc
BuildRequires:  make
BuildRequires:  pkgconfig(libpipewire-0.3)
BuildRequires:  pkgconfig(libusb-1.0)
BuildRequires:  python3
BuildRequires:  systemd-rpm-macros
Requires:       bash
Requires:       bsdtar
Requires:       coreutils
Requires:       curl
Requires:       gawk
Requires:       grep
Requires:       kmod
Requires:       polkit
Requires:       systemd
%if 0%{?suse_version}
Requires:       dbus-1
Requires:       udev
%else
Requires:       dbus
Requires:       systemd-udev
%endif
%if 0%{?suse_version}
Recommends:     libpipewire-0_3-0
%else
Recommends:     pipewire-libs
%endif
%{?systemd_requires}
# The D-Bus interface org.ruxone.Manager1, which ruxone-apps asks for.
Provides:       ruxone-manager1
# Any of our services, also ruxone-pads.
Provides:       ruxone-service
# Without it the user downloads the firmware (packaging/README.md).
%if %{with firmware}
Recommends:     ruxone-firmware
%endif
# The packages for the receiver contain the two download scripts, so they are updated together.
Requires:       (ruxone-firmware = %{version}-%{release} if ruxone-firmware)
Conflicts:      ruxoned
Conflicts:      xone-dkms
Conflicts:      xone-kmod
Conflicts:      xonedo-dkms
Conflicts:      xow

%description
ruxone-us drives Xbox Wireless receivers with libusb.
It exposes controllers through uinput and provides a D-Bus control service.

%if %{with firmware}
Installing it also installs ruxone-firmware by default. That package downloads
Microsoft's firmware for the receiver from Microsoft's Windows Update server
(catalog.s.download.windowsupdate.com) without asking. Microsoft's Terms of Use
apply to it. To leave it out, install without recommended packages.
%else
The receiver needs firmware from Microsoft, which this package does not contain.
To accept Microsoft's Terms of Use and download it, run
sudo ruxone-us-fetch-firmware --accept-terms
https://www.microsoft.com/en-us/legal/terms-of-use
%endif

%package -n ruxoned
Summary:        Settings service for the ruxone and ruxone-c kernel drivers
Requires:       bash
Requires:       bsdtar
Requires:       coreutils
Requires:       curl
Requires:       gawk
Requires:       grep
Requires:       kmod
Requires:       polkit
Requires:       systemd
%if 0%{?suse_version}
Requires:       dbus-1
Requires:       udev
%else
Requires:       dbus
Requires:       systemd-udev
%endif
%{?systemd_requires}
Provides:       ruxone-manager1
# Any of our services, also ruxone-pads.
Provides:       ruxone-service
# As in ruxone-us.
%if %{with firmware}
Recommends:     ruxone-firmware
%endif
Requires:       (ruxone-firmware = %{version}-%{release} if ruxone-firmware)
Conflicts:      ruxone-us
Conflicts:      xone-dkms
Conflicts:      xone-kmod
Conflicts:      xonedo-dkms
Conflicts:      xow

%description -n ruxoned
ruxoned gives the kernel drivers ruxone and ruxone-c for the Xbox Wireless Adapter
what the status and settings apps need: a D-Bus control service with names,
tuning, profiles and button maps. The drivers work without it, and it is of no
use without one of them. The package ruxone-us has its own service.

%if %{with firmware}
Installing it also installs ruxone-firmware by default. That package downloads
Microsoft's firmware for the receiver from Microsoft's Windows Update server
(catalog.s.download.windowsupdate.com) without asking. Microsoft's Terms of Use
apply to it. To leave it out, install without recommended packages.
%else
The receiver needs firmware from Microsoft, which this package does not contain.
To accept Microsoft's Terms of Use and download it, run
sudo ruxone-us-fetch-firmware --accept-terms
https://www.microsoft.com/en-us/legal/terms-of-use
%endif

%package -n ruxone-pads
Summary:        Tuning, profiles and button maps for Xbox controllers on a USB cable
Requires:       bash
Requires:       coreutils
Requires:       kmod
Requires:       polkit
Requires:       systemd
%if 0%{?suse_version}
Requires:       dbus-1
Requires:       udev
%else
Requires:       dbus
Requires:       systemd-udev
%endif
%{?systemd_requires}
# Not ruxone-manager1: it does nothing for a receiver.
Provides:       ruxone-service
# They share the settings files. Older ones would undo each other's changes.
Conflicts:      ruxone-us < %{version}-%{release}
Conflicts:      ruxoned < %{version}-%{release}
# Apps up to 0.2.0 do not know its bus name.
Conflicts:      ruxone-apps < 0.2.1
Conflicts:      ruxone-controllers < 0.2.1

%description -n ruxone-pads
ruxone-pads gives controllers that the kernel's driver xpad runs what the status
and settings apps need: a D-Bus control service with names, tuning, profiles and
button maps. A controller without settings stays as xpad made it.
It can stand beside ruxone-us or ruxoned, the services for the Xbox Wireless
Adapter, and uses the same settings.

%if %{with firmware}
%package -n ruxone-firmware
Summary:        Downloads Microsoft's firmware for the Xbox Wireless Adapter
BuildArch:      noarch
Requires:       (ruxone-us = %{version}-%{release} if ruxone-us)
Requires:       (ruxoned = %{version}-%{release} if ruxoned)
Requires:       bash
Requires:       bsdtar
Requires:       coreutils
Requires:       curl
Requires:       gawk
Requires:       grep
Requires:       systemd
%if 0%{?suse_version}
Requires:       udev
%else
Requires:       systemd-udev
%endif

%description -n ruxone-firmware
The Xbox Wireless Adapter does not work without firmware from Microsoft, which
this package does not contain. When a receiver is plugged in and its firmware
is missing, a systemd unit downloads it from Microsoft's Windows Update server
(catalog.s.download.windowsupdate.com) without asking, checks its hash and puts
it into /usr/lib/firmware. It works for every driver of the receiver.
Microsoft's Terms of Use apply to the firmware:
https://www.microsoft.com/en-us/legal/terms-of-use
Do not install this package if you do not accept them. Removing the package
removes the firmware.
%endif

%prep
%autosetup -a 1

%build
CARGO_TARGET_DIR=target cargo build --frozen --release -p ruxone-usd -p ruxone-us-audio -p ruxoned -p ruxone-pads
mkdir -p licenses/ruxone-us licenses/ruxoned licenses/ruxone-pads
scripts/crate-licenses.py ruxone-usd ruxone-us-audio > licenses/ruxone-us/LICENSES-rust.txt
scripts/crate-licenses.py ruxoned > licenses/ruxoned/LICENSES-rust.txt
scripts/crate-licenses.py ruxone-pads > licenses/ruxone-pads/LICENSES-rust.txt

%install
make install DESTDIR="%{buildroot}"
make install-ruxoned DESTDIR="%{buildroot}"
make install-pads DESTDIR="%{buildroot}"
%if %{with firmware}
make install-firmware-download DESTDIR="%{buildroot}"
# Names only (%%ghost), so that the downloaded files belong to the package.
for pid in 02e6 02f9 02fe 091e; do
  touch "%{buildroot}%{_prefix}/lib/firmware/xone_dongle_$pid.bin"
done
%endif

%check
# Fedora's compiler flags are for the installed programs. With them the tests
# take more than twice as long to build.
RUSTFLAGS= CARGO_TARGET_DIR=target cargo test --frozen --workspace

# ruxone-firmware.socket is left out of the %%preun macros: when one service
# replaces the other, the new package is there before the old one goes, and
# service-setup then leaves the socket to it.
%if 0%{?suse_version}
%pre
%service_add_pre ruxone-us.service ruxone-firmware.socket

%post
systemd-sysusers %{_sysusersdir}/ruxone-us.conf
%{_bindir}/systemd-tmpfiles --create %{_prefix}/lib/ruxone-us/uhid-access.conf || :
%service_add_post ruxone-us.service ruxone-firmware.socket
if [ "$1" -eq 1 ]; then %{_prefix}/lib/ruxone-us/service-setup install ruxone-us; fi
%if %{without firmware}
if [ "$1" -eq 1 ] && ! ls %{_prefix}/lib/firmware/xone_dongle_*.bin >/dev/null 2>&1; then
  echo 'The receiver needs firmware from Microsoft. To accept the terms'
  echo 'https://www.microsoft.com/en-us/legal/terms-of-use and download it, run'
  echo '  sudo ruxone-us-fetch-firmware --accept-terms'
fi
%endif

%preun
if [ "$1" -eq 0 ]; then %{_prefix}/lib/ruxone-us/service-setup remove ruxone-us; fi
%service_del_preun ruxone-us.service

%postun
%service_del_postun_without_restart ruxone-us.service ruxone-firmware.socket

%pre -n ruxoned
%service_add_pre ruxoned.service ruxone-firmware.socket

%post -n ruxoned
systemd-sysusers %{_sysusersdir}/ruxone-us.conf
%service_add_post ruxoned.service ruxone-firmware.socket
if [ "$1" -eq 1 ]; then %{_prefix}/lib/ruxone-us/service-setup install ruxoned; fi
%if %{without firmware}
if [ "$1" -eq 1 ] && ! ls %{_prefix}/lib/firmware/xone_dongle_*.bin >/dev/null 2>&1; then
  echo 'The receiver needs firmware from Microsoft. To accept the terms'
  echo 'https://www.microsoft.com/en-us/legal/terms-of-use and download it, run'
  echo '  sudo ruxone-us-fetch-firmware --accept-terms'
fi
%endif

%preun -n ruxoned
if [ "$1" -eq 0 ]; then %{_prefix}/lib/ruxone-us/service-setup remove ruxoned; fi
%service_del_preun ruxoned.service

%postun -n ruxoned
%service_del_postun_without_restart ruxoned.service ruxone-firmware.socket

%pre -n ruxone-pads
%service_add_pre ruxone-pads.service

%post -n ruxone-pads
systemd-sysusers %{_sysusersdir}/ruxone-pads.conf
%service_add_post ruxone-pads.service
if [ "$1" -eq 1 ]; then %{_prefix}/lib/ruxone-pads/service-setup install ruxone-pads; fi

%preun -n ruxone-pads
if [ "$1" -eq 0 ]; then %{_prefix}/lib/ruxone-pads/service-setup remove ruxone-pads; fi
%service_del_preun ruxone-pads.service

%postun -n ruxone-pads
%service_del_postun_without_restart ruxone-pads.service
%else
%post
%systemd_post ruxone-us.service ruxone-firmware.socket
%{_bindir}/systemd-tmpfiles --create %{_prefix}/lib/ruxone-us/uhid-access.conf || :
if [ "$1" -eq 1 ]; then %{_prefix}/lib/ruxone-us/service-setup install ruxone-us; fi
%if %{without firmware}
if [ "$1" -eq 1 ] && ! ls %{_prefix}/lib/firmware/xone_dongle_*.bin >/dev/null 2>&1; then
  echo 'The receiver needs firmware from Microsoft. To accept the terms'
  echo 'https://www.microsoft.com/en-us/legal/terms-of-use and download it, run'
  echo '  sudo ruxone-us-fetch-firmware --accept-terms'
fi
%endif

%preun
if [ "$1" -eq 0 ]; then %{_prefix}/lib/ruxone-us/service-setup remove ruxone-us; fi
%systemd_preun ruxone-us.service

%postun
%systemd_postun ruxone-us.service ruxone-firmware.socket

%post -n ruxoned
%systemd_post ruxoned.service ruxone-firmware.socket
if [ "$1" -eq 1 ]; then %{_prefix}/lib/ruxone-us/service-setup install ruxoned; fi
%if %{without firmware}
if [ "$1" -eq 1 ] && ! ls %{_prefix}/lib/firmware/xone_dongle_*.bin >/dev/null 2>&1; then
  echo 'The receiver needs firmware from Microsoft. To accept the terms'
  echo 'https://www.microsoft.com/en-us/legal/terms-of-use and download it, run'
  echo '  sudo ruxone-us-fetch-firmware --accept-terms'
fi
%endif

%preun -n ruxoned
if [ "$1" -eq 0 ]; then %{_prefix}/lib/ruxone-us/service-setup remove ruxoned; fi
%systemd_preun ruxoned.service

%postun -n ruxoned
%systemd_postun ruxoned.service ruxone-firmware.socket

%post -n ruxone-pads
%systemd_post ruxone-pads.service
if [ "$1" -eq 1 ]; then %{_prefix}/lib/ruxone-pads/service-setup install ruxone-pads; fi

%preun -n ruxone-pads
if [ "$1" -eq 0 ]; then %{_prefix}/lib/ruxone-pads/service-setup remove ruxone-pads; fi
%systemd_preun ruxone-pads.service

%postun -n ruxone-pads
%systemd_postun ruxone-pads.service
%endif

%if %{with firmware}
%post -n ruxone-firmware
if [ "$1" -eq 1 ]; then
  echo 'ruxone-firmware: the firmware for a plugged-in receiver is downloaded from Microsoft.'
  echo "Microsoft's Terms of Use apply: https://www.microsoft.com/en-us/legal/terms-of-use"
fi

# A receiver that is there already; for later ones udev starts the same unit.
# In the background and never an error: the installation does not depend on it.
%posttrans -n ruxone-firmware
if [ -d /run/systemd/system ]; then
  udevadm control --reload || :
  for dir in /sys/bus/usb/devices/*; do
    [ "$(cat "$dir/idVendor" 2>/dev/null)" = 045e ] || continue
    pid=$(cat "$dir/idProduct" 2>/dev/null) || continue
    case $pid in
      02e6 | 02f9 | 02fe | 091e) systemctl --no-block start "ruxone-firmware-download@$pid.service" || : ;;
    esac
  done
fi
:

%preun -n ruxone-firmware
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then
  systemctl stop 'ruxone-firmware-download@*.service' || :
  systemctl reset-failed 'ruxone-firmware-download@*.service' || :
fi
%endif

%files
%license LICENSE licenses/ruxone-us/LICENSES-rust.txt
%doc README.md NOTICE.md
%{_bindir}/ruxone-usd
%{_bindir}/ruxone-us-audio
%{_bindir}/ruxone-us-fetch-firmware
%{_bindir}/ruxone-us-firmware-helper
%dir %{_prefix}/lib/ruxone-us
%{_prefix}/lib/ruxone-us/service-setup
%{_prefix}/lib/ruxone-us/uhid-access.conf
%{_prefix}/lib/ruxone-us/uinput-access.conf
%dir %{_prefix}/lib/firmware
%{_unitdir}/ruxone-firmware.socket
%{_unitdir}/ruxone-firmware@.service
%{_unitdir}/ruxone-us.service
%{_userunitdir}/ruxone-us-audio.service
%dir %{_userunitdir}/pipewire.service.wants
%{_userunitdir}/pipewire.service.wants/ruxone-us-audio.service
%{_udevrulesdir}/72-ruxone-us.rules
%{_sysusersdir}/ruxone-us.conf
%if 0%{?suse_version}
# No package in the build owns this folder there, and openSUSE checks that.
%dir %{_modulesloaddir}
%endif
%{_modulesloaddir}/ruxone-us.conf
%{_datadir}/dbus-1/system.d/org.ruxone.Manager1.conf
%{_datadir}/polkit-1/actions/org.ruxone.policy

%files -n ruxoned
%license LICENSE licenses/ruxoned/LICENSES-rust.txt
%doc README.md NOTICE.md docs/dbus.md
%{_bindir}/ruxoned
%{_bindir}/ruxone-us-fetch-firmware
%{_bindir}/ruxone-us-firmware-helper
%dir %{_prefix}/lib/ruxone-us
%{_prefix}/lib/ruxone-us/service-setup
%{_prefix}/lib/ruxone-us/uinput-access.conf
%dir %{_prefix}/lib/firmware
%{_unitdir}/ruxone-firmware.socket
%{_unitdir}/ruxone-firmware@.service
%{_unitdir}/ruxoned.service
%{_udevrulesdir}/72-ruxoned.rules
%{_udevrulesdir}/72-ruxoned-hide.rules
%{_sysusersdir}/ruxone-us.conf
%{_datadir}/dbus-1/system.d/org.ruxone.Manager1.conf
%{_datadir}/polkit-1/actions/org.ruxone.policy

%files -n ruxone-pads
%license LICENSE licenses/ruxone-pads/LICENSES-rust.txt
%doc README.md NOTICE.md docs/dbus.md
%{_bindir}/ruxone-pads
%dir %{_prefix}/lib/ruxone-pads
%{_prefix}/lib/ruxone-pads/service-setup
%{_prefix}/lib/ruxone-pads/uinput-access.conf
%{_unitdir}/ruxone-pads.service
%{_udevrulesdir}/72-ruxone-pads.rules
%{_udevrulesdir}/72-ruxone-pads-hide.rules
%{_sysusersdir}/ruxone-pads.conf
%{_datadir}/dbus-1/system.d/org.ruxone.Pads1.conf
%{_datadir}/polkit-1/actions/org.ruxone.pads.policy

%if %{with firmware}
%files -n ruxone-firmware
%license LICENSE
%{_bindir}/ruxone-us-fetch-firmware
%{_bindir}/ruxone-us-firmware-helper
%dir %{_prefix}/lib/firmware
%ghost %attr(0644,root,root) %{_prefix}/lib/firmware/xone_dongle_02e6.bin
%ghost %attr(0644,root,root) %{_prefix}/lib/firmware/xone_dongle_02f9.bin
%ghost %attr(0644,root,root) %{_prefix}/lib/firmware/xone_dongle_02fe.bin
%ghost %attr(0644,root,root) %{_prefix}/lib/firmware/xone_dongle_091e.bin
%{_unitdir}/ruxone-firmware-download@.service
%{_udevrulesdir}/71-ruxone-firmware.rules
%endif

%changelog
* Fri Jan 01 2027 ruxone-us maintainers <ruxone.dev@gmail.com> - 0.4.0-1
- See CHANGELOG.md in the source archive.
