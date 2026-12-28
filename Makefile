PREFIX ?= /usr
LIBEXECDIR ?= $(PREFIX)/libexec
DATADIR ?= $(PREFIX)/share
LIBDIR ?= $(PREFIX)/lib
SYSTEMD_USER_UNIT_DIR ?= $(LIBDIR)/systemd/user
DESTDIR ?=
CARGO ?= cargo

PORTAL_DESCRIPTOR_DIR = $(DATADIR)/xdg-desktop-portal/portals
PORTAL_CONFIG_DIR = $(DATADIR)/xdg-desktop-portal
DBUS_SERVICE_DIR ?= $(DATADIR)/dbus-1/services

.PHONY: all build test install install-files uninstall

all: build

build:
	$(CARGO) build --release

test:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --all-targets -- -D warnings
	$(CARGO) test

install-files:
	install -Dm644 packaging/foxycat.portal $(DESTDIR)$(PORTAL_DESCRIPTOR_DIR)/foxycat.portal
	install -Dm644 packaging/foxycat-portals.conf $(DESTDIR)$(PORTAL_CONFIG_DIR)/foxycat-portals.conf
	install -Dm644 packaging/foxycat-portal.service $(DESTDIR)$(SYSTEMD_USER_UNIT_DIR)/foxycat-portal.service
	install -Dm644 packaging/org.freedesktop.impl.portal.desktop.foxycat.service $(DESTDIR)$(DBUS_SERVICE_DIR)/org.freedesktop.impl.portal.desktop.foxycat.service

install: build install-files
	install -Dm755 target/release/foxycat-portal $(DESTDIR)$(LIBEXECDIR)/foxycat-portal

uninstall:
	rm -f $(DESTDIR)$(LIBEXECDIR)/foxycat-portal
	rm -f $(DESTDIR)$(PORTAL_DESCRIPTOR_DIR)/foxycat.portal
	rm -f $(DESTDIR)$(PORTAL_CONFIG_DIR)/foxycat-portals.conf
	rm -f $(DESTDIR)$(SYSTEMD_USER_UNIT_DIR)/foxycat-portal.service
	rm -f $(DESTDIR)$(DBUS_SERVICE_DIR)/org.freedesktop.impl.portal.desktop.foxycat.service
