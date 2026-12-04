# RustBox Makefile (BusyBox-style build, install, rootfs & initramfs targets)
#
# Common usage:
#   make                         # Build release binary (default)
#   make debug                   # Build debug binary
#   make test                    # Run all unit & integration tests
#   make install                 # Install binary + BusyBox links into ./_install
#   make install PREFIX=/tmp/rb  # Install into custom directory
#   make rootfs                  # Build minimal Linux rootfs (with /etc/inittab & /etc/init.d/rcS)
#   make initramfs               # Package rootfs into rustbox-initramfs.cpio.gz
#   make minimal                 # Build trimmed binary (init + shell only)
#   make help                    # Show all targets and variables

SHELL := /bin/sh

CARGO               ?= cargo
PROFILE             ?= release
TARGET              ?=
FEATURES            ?=
NO_DEFAULT_FEATURES ?= 0
PREFIX              ?= _install
DESTDIR             ?=
LINK_FLAG           ?= -s
INITRAMFS_OUT       ?= rustbox-initramfs.cpio.gz

CARGO_FLAGS := -p rustbox
ifeq ($(PROFILE),release)
  CARGO_FLAGS += --release
  TARGET_PROFILE_DIR := release
else
  TARGET_PROFILE_DIR := debug
endif

ifneq ($(TARGET),)
  CARGO_FLAGS += --target $(TARGET)
  BIN_DIR := target/$(TARGET)/$(TARGET_PROFILE_DIR)
else
  BIN_DIR := target/$(TARGET_PROFILE_DIR)
endif

ifeq ($(NO_DEFAULT_FEATURES),1)
  CARGO_FLAGS += --no-default-features
endif

ifneq ($(FEATURES),)
  CARGO_FLAGS += --features $(FEATURES)
endif

RUSTBOX_BIN  := $(BIN_DIR)/rustbox
INSTALL_ROOT := $(if $(DESTDIR),$(DESTDIR)/$(PREFIX),$(PREFIX))

.DEFAULT_GOAL := all

.PHONY: all build debug release minimal init-only \
        musl-x86_64 musl-aarch64 \
        test check fmt fmt-check clippy \
        list list-full demo-init \
        install rootfs initramfs \
        uninstall clean distclean help

all: build

##@ Build

build: ## Build rustbox (respects PROFILE, TARGET, FEATURES, NO_DEFAULT_FEATURES)
	$(CARGO) build $(CARGO_FLAGS)
	@ls -lh "$(RUSTBOX_BIN)"

debug: ## Build debug binary
	@$(MAKE) build PROFILE=debug

release: ## Build size-optimized release binary
	@$(MAKE) build PROFILE=release

minimal: ## Build minimal rustbox (init + brush shell only)
	@$(MAKE) build PROFILE=$(PROFILE) NO_DEFAULT_FEATURES=1 FEATURES=init,shell

init-only: ## Build ultra-minimal rustbox (rustbox-init only)
	@$(MAKE) build PROFILE=$(PROFILE) NO_DEFAULT_FEATURES=1 FEATURES=init

musl-x86_64: ## Cross-compile static Linux x86_64-unknown-linux-musl binary
	@$(MAKE) build PROFILE=release TARGET=x86_64-unknown-linux-musl

musl-aarch64: ## Cross-compile static Linux aarch64-unknown-linux-musl binary
	@$(MAKE) build PROFILE=release TARGET=aarch64-unknown-linux-musl

##@ Quality & Testing

test: ## Run all workspace unit and integration tests
	$(CARGO) test --workspace

check: ## Fast type-check all workspace crates and minimal feature sets
	$(CARGO) check --workspace
	$(CARGO) check -p rustbox --no-default-features --features init
	$(CARGO) check -p rustbox --no-default-features --features init,shell

fmt: ## Format Rust source files with rustfmt
	$(CARGO) fmt --all

fmt-check: ## Verify Rust formatting without modifying files
	$(CARGO) fmt --all -- --check

clippy: ## Run Clippy lints across the workspace
	$(CARGO) clippy --workspace --all-targets

##@ Inspection & Demo

list: build ## Print all compiled-in applet names
	@"$(RUSTBOX_BIN)" --list

list-full: build ## Print all compiled-in applets with BusyBox relative paths
	@"$(RUSTBOX_BIN)" --list-full

demo-init: build ## Dry-run rustbox-init against examples/inittab.local
	@"$(RUSTBOX_BIN)" init --dry-run -f examples/inittab.local
	@echo ""
	@echo "To run a live safe non-PID-1 session:"
	@echo "  $(RUSTBOX_BIN) init --no-pid1-check --verbose -f examples/inittab.local"

##@ Install & RootFS Packaging

install: build ## Install rustbox binary and applet links into PREFIX (default: _install)
	@mkdir -p "$(INSTALL_ROOT)/bin"
	@cp "$(RUSTBOX_BIN)" "$(INSTALL_ROOT)/bin/rustbox"
	@chmod 0755 "$(INSTALL_ROOT)/bin/rustbox"
	@"$(INSTALL_ROOT)/bin/rustbox" --install $(LINK_FLAG) "$(INSTALL_ROOT)"
	@echo "Installed RustBox into $(INSTALL_ROOT)"

rootfs: build ## Assemble a minimal self-contained Linux rootfs (with relative symlinks & /etc/inittab)
	@mkdir -p "$(INSTALL_ROOT)/bin" "$(INSTALL_ROOT)/sbin" \
	          "$(INSTALL_ROOT)/usr/bin" "$(INSTALL_ROOT)/usr/sbin" \
	          "$(INSTALL_ROOT)/etc/init.d" "$(INSTALL_ROOT)/dev" \
	          "$(INSTALL_ROOT)/proc" "$(INSTALL_ROOT)/sys" \
	          "$(INSTALL_ROOT)/tmp" "$(INSTALL_ROOT)/root"
	@chmod 1777 "$(INSTALL_ROOT)/tmp"
	@cp "$(RUSTBOX_BIN)" "$(INSTALL_ROOT)/bin/rustbox"
	@chmod 0755 "$(INSTALL_ROOT)/bin/rustbox"
	@if [ -n "$(TARGET)" ]; then \
		list_cmd="$(CARGO) run --quiet -p rustbox $(if $(filter 1,$(NO_DEFAULT_FEATURES)),--no-default-features,) $(if $(FEATURES),--features $(FEATURES),) -- --list-full"; \
	else \
		list_cmd='"$(RUSTBOX_BIN)" --list-full'; \
	fi; \
	for rel in $$(eval "$$list_cmd"); do \
		case "$$rel" in \
			bin/*)      target="rustbox" ;; \
			sbin/*)     target="../bin/rustbox" ;; \
			usr/bin/*)  target="../../bin/rustbox" ;; \
			usr/sbin/*) target="../../bin/rustbox" ;; \
			*)          target="bin/rustbox" ;; \
		esac; \
		ln -sf "$$target" "$(INSTALL_ROOT)/$$rel"; \
	done
	@cp examples/inittab "$(INSTALL_ROOT)/etc/inittab"
	@printf '#!/bin/sh\nmount -t proc proc /proc 2>/dev/null || true\nmount -t sysfs sysfs /sys 2>/dev/null || true\necho "RustBox rootfs initialized."\n' \
		> "$(INSTALL_ROOT)/etc/init.d/rcS"
	@chmod 0755 "$(INSTALL_ROOT)/etc/init.d/rcS"
	@echo "Assembled minimal rootfs in $(INSTALL_ROOT)"

initramfs: rootfs ## Package rootfs into a bootable gzipped newc cpio archive (INITRAMFS_OUT)
	@case "$(INITRAMFS_OUT)" in \
		/*) out_abs="$(INITRAMFS_OUT)" ;; \
		*)  out_abs="$$(pwd)/$(INITRAMFS_OUT)" ;; \
	esac; \
	mkdir -p "$$(dirname "$$out_abs")"; \
	(cd "$(INSTALL_ROOT)" && find . -print0 | cpio -0 -o -H newc 2>/dev/null | gzip -9 > "$$out_abs")
	@ls -lh "$(INITRAMFS_OUT)"

##@ Cleanup

uninstall: ## Remove installed directory (PREFIX)
	rm -rf "$(INSTALL_ROOT)"

clean: ## Remove generated _install rootfs and initramfs archive
	rm -rf "$(INSTALL_ROOT)" "$(INITRAMFS_OUT)"

distclean: clean ## Remove generated artifacts and Cargo target directory
	$(CARGO) clean

help: ## Display this help message
	@echo "RustBox Makefile"
	@echo ""
	@echo "Variables:"
	@echo "  PROFILE=$(PROFILE) (release|debug)"
	@echo "  PREFIX=$(PREFIX) (install/rootfs destination)"
	@echo "  DESTDIR=$(DESTDIR) (optional staging prefix)"
	@echo "  TARGET=$(TARGET) (optional Rust cross-compile target triple)"
	@echo "  FEATURES=$(FEATURES) (optional Cargo features)"
	@echo "  NO_DEFAULT_FEATURES=$(NO_DEFAULT_FEATURES) (set 1 to disable default features)"
	@echo "  LINK_FLAG=$(LINK_FLAG) (-s for symlinks, empty for hardlinks)"
	@echo "  INITRAMFS_OUT=$(INITRAMFS_OUT)"
	@echo ""
	@awk 'BEGIN {FS = ":.*##"} \
		/^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) } \
		/^[a-zA-Z0-9_-]+:.*##/ { printf "  \033[36m%-16s\033[0m %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
