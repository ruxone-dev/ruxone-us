# SPDX-License-Identifier: GPL-2.0-or-later
DAEMON ?= target/release/ruxone-usd
CARGO ?= cargo
# `no` leaves out headset sound and its need for PipeWire and clang.
AUDIO ?= yes
AUDIO_PROGRAM ?= target/release/ruxone-us-audio

RUXONED ?= target/release/ruxoned
PADS ?= target/release/ruxone-pads

.PHONY: build build-ruxoned build-pads install install-ruxoned install-pads install-firmware-download uninstall uninstall-ruxoned uninstall-pads
build:
	$(CARGO) build --locked --release -p ruxone-usd $(if $(filter no,$(AUDIO)),,-p ruxone-us-audio)

# The service of the kernel drivers ruxone and ruxone-c. Without PipeWire and clang.
build-ruxoned:
	$(CARGO) build --locked --release -p ruxoned

# The service for controllers of other drivers. It stands beside either of the
# others. Without PipeWire and clang.
build-pads:
	$(CARGO) build --locked --release -p ruxone-pads

# What ruxone-usd and ruxoned need: the account, its access to /dev/uinput, the D-Bus and
# polkit policies and the firmware download. That unit may write to
# /usr/lib/firmware only, and cannot create it.
define INSTALL_SHARED
	install -Dm755 scripts/fetch-firmware.sh "$(DESTDIR)/usr/bin/ruxone-us-fetch-firmware"
	install -Dm755 scripts/firmware-helper.sh "$(DESTDIR)/usr/bin/ruxone-us-firmware-helper"
	install -Dm755 scripts/service-setup.sh "$(DESTDIR)/usr/lib/ruxone-us/service-setup"
	test -d "$(DESTDIR)/usr/lib/firmware" || install -d "$(DESTDIR)/usr/lib/firmware"
	install -Dm644 data/systemd/ruxone-firmware.socket "$(DESTDIR)/usr/lib/systemd/system/ruxone-firmware.socket"
	install -Dm644 data/systemd/ruxone-firmware@.service "$(DESTDIR)/usr/lib/systemd/system/ruxone-firmware@.service"
	install -Dm644 data/sysusers/ruxone-us.conf "$(DESTDIR)/usr/lib/sysusers.d/ruxone-us.conf"
	install -Dm644 data/udev/uinput-access.conf "$(DESTDIR)/usr/lib/ruxone-us/uinput-access.conf"
	install -Dm644 data/dbus/org.ruxone.Manager1.conf "$(DESTDIR)/usr/share/dbus-1/system.d/org.ruxone.Manager1.conf"
	install -Dm644 data/polkit/org.ruxone.policy "$(DESTDIR)/usr/share/polkit-1/actions/org.ruxone.policy"
endef

install:
	@test -x "$(DAEMON)" || { echo "Missing $(DAEMON). Run make build before installing." >&2; exit 1; }
	$(INSTALL_SHARED)
	install -Dm755 "$(DAEMON)" "$(DESTDIR)/usr/bin/ruxone-usd"
	install -Dm644 data/systemd/ruxone-us.service "$(DESTDIR)/usr/lib/systemd/system/ruxone-us.service"
	install -Dm644 data/udev/72-ruxone-us.rules "$(DESTDIR)/usr/lib/udev/rules.d/72-ruxone-us.rules"
	install -Dm644 data/uhid-access.conf "$(DESTDIR)/usr/lib/ruxone-us/uhid-access.conf"
	# Older test builds applied the ACL during automatic boot setup.
	rm -f -- "$(DESTDIR)/usr/lib/tmpfiles.d/ruxone-us.conf"
	install -Dm644 data/modules-load/ruxone-us.conf "$(DESTDIR)/usr/lib/modules-load.d/ruxone-us.conf"
ifneq ($(AUDIO),no)
	install -Dm755 "$(AUDIO_PROGRAM)" "$(DESTDIR)/usr/bin/ruxone-us-audio"
	install -Dm644 data/systemd-user/ruxone-us-audio.service "$(DESTDIR)/usr/lib/systemd/user/ruxone-us-audio.service"
	install -d "$(DESTDIR)/usr/lib/systemd/user/pipewire.service.wants"
	ln -sf ../ruxone-us-audio.service "$(DESTDIR)/usr/lib/systemd/user/pipewire.service.wants/ruxone-us-audio.service"
endif

install-ruxoned:
	@test -x "$(RUXONED)" || { echo "Missing $(RUXONED). Run make build-ruxoned before installing." >&2; exit 1; }
	$(INSTALL_SHARED)
	install -Dm755 "$(RUXONED)" "$(DESTDIR)/usr/bin/ruxoned"
	install -Dm644 data/systemd/ruxoned.service "$(DESTDIR)/usr/lib/systemd/system/ruxoned.service"
	install -Dm644 data/udev/72-ruxoned.rules "$(DESTDIR)/usr/lib/udev/rules.d/72-ruxoned.rules"
	install -Dm644 data/udev/72-ruxoned-hide.rules "$(DESTDIR)/usr/lib/udev/rules.d/72-ruxoned-hide.rules"

# Shares no file with the others, so that its package can stand beside theirs.
# The account in ruxone-pads.conf is the same one.
install-pads:
	@test -x "$(PADS)" || { echo "Missing $(PADS). Run make build-pads before installing." >&2; exit 1; }
	install -Dm755 "$(PADS)" "$(DESTDIR)/usr/bin/ruxone-pads"
	install -Dm755 scripts/service-setup.sh "$(DESTDIR)/usr/lib/ruxone-pads/service-setup"
	install -Dm644 data/udev/uinput-access.conf "$(DESTDIR)/usr/lib/ruxone-pads/uinput-access.conf"
	install -Dm644 data/sysusers/ruxone-us.conf "$(DESTDIR)/usr/lib/sysusers.d/ruxone-pads.conf"
	install -Dm644 data/systemd/ruxone-pads.service "$(DESTDIR)/usr/lib/systemd/system/ruxone-pads.service"
	install -Dm644 data/udev/72-ruxone-pads.rules "$(DESTDIR)/usr/lib/udev/rules.d/72-ruxone-pads.rules"
	install -Dm644 data/udev/72-ruxone-pads-hide.rules "$(DESTDIR)/usr/lib/udev/rules.d/72-ruxone-pads-hide.rules"
	install -Dm644 data/dbus/org.ruxone.Pads1.conf "$(DESTDIR)/usr/share/dbus-1/system.d/org.ruxone.Pads1.conf"
	install -Dm644 data/polkit/org.ruxone.pads.policy "$(DESTDIR)/usr/share/polkit-1/actions/org.ruxone.pads.policy"

# Downloads the firmware without a question, so only a package whose purpose
# that is may install it. The helper and the fetcher come with `install` and
# `install-ruxoned`.
install-firmware-download:
	install -Dm644 data/systemd/ruxone-firmware-download@.service "$(DESTDIR)/usr/lib/systemd/system/ruxone-firmware-download@.service"
	install -Dm644 data/udev/71-ruxone-firmware.rules "$(DESTDIR)/usr/lib/udev/rules.d/71-ruxone-firmware.rules"

SHARED = \
	"$(DESTDIR)/usr/bin/ruxone-us-fetch-firmware" \
	"$(DESTDIR)/usr/bin/ruxone-us-firmware-helper" \
	"$(DESTDIR)/usr/lib/ruxone-us/service-setup" \
	"$(DESTDIR)/usr/lib/systemd/system/ruxone-firmware.socket" \
	"$(DESTDIR)/usr/lib/systemd/system/ruxone-firmware@.service" \
	"$(DESTDIR)/usr/lib/sysusers.d/ruxone-us.conf" \
	"$(DESTDIR)/usr/lib/ruxone-us/uinput-access.conf" \
	"$(DESTDIR)/usr/share/dbus-1/system.d/org.ruxone.Manager1.conf" \
	"$(DESTDIR)/usr/share/polkit-1/actions/org.ruxone.policy"

uninstall:
	rm -f -- "$(DESTDIR)/usr/bin/ruxone-usd" \
		"$(DESTDIR)/usr/bin/ruxone-us-audio" \
		"$(DESTDIR)/usr/lib/systemd/user/ruxone-us-audio.service" \
		"$(DESTDIR)/usr/lib/systemd/user/pipewire.service.wants/ruxone-us-audio.service" \
		"$(DESTDIR)/usr/lib/systemd/system/ruxone-us.service" \
		"$(DESTDIR)/usr/lib/udev/rules.d/72-ruxone-us.rules" \
		"$(DESTDIR)/usr/lib/ruxone-us/uhid-access.conf" \
		"$(DESTDIR)/usr/lib/tmpfiles.d/ruxone-us.conf" \
		"$(DESTDIR)/usr/lib/modules-load.d/ruxone-us.conf"
# ruxoned uses the same files.
	test -e "$(DESTDIR)/usr/bin/ruxoned" || rm -f -- $(SHARED)
	rmdir "$(DESTDIR)/usr/lib/ruxone-us" 2>/dev/null || true

# Stop the service first: service-setup remove ruxoned.
uninstall-ruxoned:
	rm -f -- "$(DESTDIR)/usr/bin/ruxoned" \
		"$(DESTDIR)/usr/lib/systemd/system/ruxoned.service" \
		"$(DESTDIR)/usr/lib/udev/rules.d/72-ruxoned.rules" \
		"$(DESTDIR)/usr/lib/udev/rules.d/72-ruxoned-hide.rules"
	test -e "$(DESTDIR)/usr/bin/ruxone-usd" || rm -f -- $(SHARED)
	rmdir "$(DESTDIR)/usr/lib/ruxone-us" 2>/dev/null || true

# Stop the service first: service-setup remove ruxone-pads.
uninstall-pads:
	rm -f -- "$(DESTDIR)/usr/bin/ruxone-pads" \
		"$(DESTDIR)/usr/lib/ruxone-pads/service-setup" \
		"$(DESTDIR)/usr/lib/ruxone-pads/uinput-access.conf" \
		"$(DESTDIR)/usr/lib/sysusers.d/ruxone-pads.conf" \
		"$(DESTDIR)/usr/lib/systemd/system/ruxone-pads.service" \
		"$(DESTDIR)/usr/lib/udev/rules.d/72-ruxone-pads.rules" \
		"$(DESTDIR)/usr/lib/udev/rules.d/72-ruxone-pads-hide.rules" \
		"$(DESTDIR)/usr/share/dbus-1/system.d/org.ruxone.Pads1.conf" \
		"$(DESTDIR)/usr/share/polkit-1/actions/org.ruxone.pads.policy"
	rmdir "$(DESTDIR)/usr/lib/ruxone-pads" 2>/dev/null || true
