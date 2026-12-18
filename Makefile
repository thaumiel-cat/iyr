# Build and install iyr for the current user.
#
#   make install                 -> ~/.local/bin/iyr (+ desktop entry)
#   make install PREFIX=/usr/local   (system-wide; run with sudo)
#   make uninstall

PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
DATADIR ?= $(PREFIX)/share
DESTDIR ?=
CARGO ?= cargo
CARGO_BUILD_ARGS ?=
TARGET_DIR ?= $(or $(CARGO_TARGET_DIR),target)

BIN := $(TARGET_DIR)/release/iyr
DESKTOP := $(DESTDIR)$(DATADIR)/applications/iyr.desktop
ICONDIR := $(DESTDIR)$(DATADIR)/icons/hicolor
ICON := $(ICONDIR)/scalable/apps/iyr.svg

.PHONY: all build install uninstall test check

all: build

build:
	$(CARGO) build --release $(CARGO_BUILD_ARGS)

install: build
	install -Dm755 "$(BIN)" "$(DESTDIR)$(BINDIR)/iyr"
	mkdir -p "$(dir $(DESKTOP))"
	sed "s|@BINDIR@|$(BINDIR)|g" packaging/iyr.desktop.in > "$(DESKTOP)"
	chmod 644 "$(DESKTOP)"
	install -Dm644 packaging/iyr.svg "$(ICON)"
	-@command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$(ICONDIR)" || true
	-@command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$(dir $(DESKTOP))" || true
	@echo "Installed $(DESTDIR)$(BINDIR)/iyr"
	@case ":$$PATH:" in *":$(BINDIR):"*) ;; *) echo "Note: $(BINDIR) is not on your PATH." ;; esac

uninstall:
	rm -f "$(DESTDIR)$(BINDIR)/iyr" "$(DESKTOP)" "$(ICON)"
	-@command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$(ICONDIR)" || true
	-@command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$(dir $(DESKTOP))" || true

test:
	$(CARGO) test $(CARGO_BUILD_ARGS)

check:
	$(CARGO) fmt --all --check
	$(CARGO) clippy --all-targets $(CARGO_BUILD_ARGS) -- -D warnings
	$(CARGO) test $(CARGO_BUILD_ARGS)
