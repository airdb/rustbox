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
#   make minimal                                  # Build trimmed binary (init + shell only)
#   IMAGE_TAG=0.1.0 make compose-buildx           # Build multi-arch (amd64 + arm64) images (no push)
#   IMAGE_TAG=0.1.0 make compose-push             # Build and push multi-arch (amd64 + arm64) images
#   make help                                     # Show all targets and variables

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
DOCKER              ?= docker
COMPOSE             ?= $(DOCKER) compose
IMAGE_NAME          ?= rustbox
IMAGE_TAG           ?= latest
DOCKER_TARGET       ?= runtime
ARCH                ?=
DIST_DIR            ?= dist
BOOT_MODE           ?= uefi
ESP_MB              ?= 48
ROOTFS_MB           ?= 128
SLOT_MB             ?= 32
DATA_MB             ?= 64
IOT_EXTRAS          ?= 0
VM_MEM              ?= 256M
VM_CPUS             ?= 2
SSH_PORT            ?= 2222
CLOUD_INIT_IMG      ?=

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
        vm-image orb-image iot-image iot-run iot-test bsp-image vm-run vm-test vm-clean \
        docker-build docker-build-init docker-run docker-run-init \
        compose-build compose-buildx compose-push compose-up compose-down compose-shell compose-init \
        uninstall clean distclean help

all: help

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

rootfs: build ## Assemble a minimal self-contained Linux rootfs (with relative symlinks, /etc/inittab & /etc/apt)
	@mkdir -p "$(INSTALL_ROOT)/bin" "$(INSTALL_ROOT)/sbin" \
	          "$(INSTALL_ROOT)/usr/bin" "$(INSTALL_ROOT)/usr/sbin" \
	          "$(INSTALL_ROOT)/usr/lib" "$(INSTALL_ROOT)/usr/lib64" \
	          "$(INSTALL_ROOT)/usr/local/bin" "$(INSTALL_ROOT)/usr/local/sbin" \
	          "$(INSTALL_ROOT)/usr/local/lib" "$(INSTALL_ROOT)/usr/local/share" \
	          "$(INSTALL_ROOT)/etc/init.d" "$(INSTALL_ROOT)/etc/apt/sources.list.d" \
	          "$(INSTALL_ROOT)/etc/alternatives" "$(INSTALL_ROOT)/etc/ssl/certs" \
	          "$(INSTALL_ROOT)/var/lib/apt/lists" "$(INSTALL_ROOT)/var/cache/apt/archives" \
	          "$(INSTALL_ROOT)/var/lib/dpkg/info" "$(INSTALL_ROOT)/var/lib/dpkg/alternatives" \
	          "$(INSTALL_ROOT)/var/log" "$(INSTALL_ROOT)/var/tmp" "$(INSTALL_ROOT)/var/www" \
	          "$(INSTALL_ROOT)/run" "$(INSTALL_ROOT)/dev" "$(INSTALL_ROOT)/proc" "$(INSTALL_ROOT)/sys" \
	          "$(INSTALL_ROOT)/opt" "$(INSTALL_ROOT)/home" "$(INSTALL_ROOT)/mnt" "$(INSTALL_ROOT)/srv" \
	          "$(INSTALL_ROOT)/tmp" "$(INSTALL_ROOT)/root"
	@chmod 1777 "$(INSTALL_ROOT)/tmp" "$(INSTALL_ROOT)/var/tmp"
	@ln -sf usr/lib "$(INSTALL_ROOT)/lib"
	@ln -sf usr/lib64 "$(INSTALL_ROOT)/lib64"
	@ln -sf /run "$(INSTALL_ROOT)/var/run"
	@touch "$(INSTALL_ROOT)/var/lib/dpkg/status"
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
	@cp examples/sources.list "$(INSTALL_ROOT)/etc/apt/sources.list"
	@cp examples/issue "$(INSTALL_ROOT)/etc/issue"
	@cp examples/motd "$(INSTALL_ROOT)/etc/motd"
	@cp examples/profile "$(INSTALL_ROOT)/etc/profile"
	@cp examples/profile "$(INSTALL_ROOT)/etc/bash.bashrc"
	@cp examples/passwd "$(INSTALL_ROOT)/etc/passwd"
	@cp examples/group "$(INSTALL_ROOT)/etc/group"
	@cp examples/nsswitch.conf "$(INSTALL_ROOT)/etc/nsswitch.conf"
	@if [ -r /etc/ssl/certs/ca-certificates.crt ]; then \
		cp /etc/ssl/certs/ca-certificates.crt "$(INSTALL_ROOT)/etc/ssl/certs/ca-certificates.crt"; \
	fi
	@cp examples/install-latest-go.sh "$(INSTALL_ROOT)/usr/local/bin/install-latest-go.sh"
	@chmod 0755 "$(INSTALL_ROOT)/usr/local/bin/install-latest-go.sh"
	@cp examples/install-latest-mise.sh "$(INSTALL_ROOT)/usr/local/bin/install-latest-mise.sh"
	@chmod 0755 "$(INSTALL_ROOT)/usr/local/bin/install-latest-mise.sh"
	@build_id="$$(date -u +%Y-%m-%dT%H:%M:%SZ)"; \
	if [ -n "$(TARGET)" ]; then \
		rb_ver="RustBox (target $(TARGET))"; \
	else \
		rb_ver="$$("$(INSTALL_ROOT)/bin/rustbox" --version)"; \
	fi; \
	printf 'NAME="RustBox OSFun/Linux"\nID=rustbox\nVERSION_ID="0.1"\nPRETTY_NAME="RustBox OSFun/Linux 0.1"\nBUILD_ID="%s"\nHOME_URL="https://github.com/airdb/rustbox"\nRUSTBOX_VERSION="%s"\n' \
		"$$build_id" "$$rb_ver" > "$(INSTALL_ROOT)/etc/os-release"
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

##@ VM Image

vm-image: ## Build bootable VM disk images (.img, .qcow2, vmlinuz, initramfs, rootfs.ext4) into DIST_DIR
	DOCKER="$(DOCKER)" ARCH="$(ARCH)" DIST_DIR="$(DIST_DIR)" \
	ESP_MB="$(ESP_MB)" ROOTFS_MB="$(ROOTFS_MB)" \
	FEATURES="$(FEATURES)" NO_DEFAULT_FEATURES="$(NO_DEFAULT_FEATURES)" \
		./scripts/build-vm-image.sh

orb-image: ## Build OrbStack Machine rootfs archive (dist/rustbox-orb-<arch>.tar.zst)
	DOCKER="$(DOCKER)" ARCH="$(ARCH)" DIST_DIR="$(DIST_DIR)" \
	FEATURES="$(FEATURES)" NO_DEFAULT_FEATURES="$(NO_DEFAULT_FEATURES)" \
		./scripts/build-orb-image.sh

iot-image: ## Build power-loss-safe A/B IoT image (SquashFS+OverlayFS, optional IOT_EXTRAS=1)
	DOCKER="$(DOCKER)" ARCH="$(ARCH)" DIST_DIR="$(DIST_DIR)" \
	ESP_MB="$(ESP_MB)" SLOT_MB="$(SLOT_MB)" DATA_MB="$(DATA_MB)" IOT_EXTRAS="$(IOT_EXTRAS)" \
	FEATURES="$(FEATURES)" NO_DEFAULT_FEATURES="$(NO_DEFAULT_FEATURES)" \
		./scripts/build-iot-image.sh

iot-run: ## Boot built IoT A/B SquashFS+OverlayFS image in QEMU with PCI hardware watchdog
	@arch="$(ARCH)"; \
	if [ -z "$$arch" ]; then \
		case "$$(uname -m)" in arm64|aarch64) arch=arm64 ;; *) arch=amd64 ;; esac; \
	fi; \
	ARCH="$$arch" DIST_DIR="$(DIST_DIR)" BOOT_MODE=uefi \
	DISK_FILE="$(DIST_DIR)/rustbox-iot-$$arch.qcow2" \
	VM_MEM="$(VM_MEM)" VM_CPUS="$(VM_CPUS)" SSH_PORT="$(SSH_PORT)" \
	QEMU_EXTRA_ARGS="-device i6300esb -watchdog-action reset" \
		./scripts/run-vm.sh

iot-test: ## Run headless QEMU smoke test on the A/B SquashFS+OverlayFS IoT image
	@arch="$(ARCH)"; \
	if [ -z "$$arch" ]; then \
		case "$$(uname -m)" in arm64|aarch64) arch=arm64 ;; *) arch=amd64 ;; esac; \
	fi; \
	ARCH="$$arch" DIST_DIR="$(DIST_DIR)" BOOT_MODE=uefi \
	DISK_FILE="$(DIST_DIR)/rustbox-iot-$$arch.qcow2" \
	VM_MEM="$(VM_MEM)" VM_CPUS="$(VM_CPUS)" SSH_PORT=0 \
	QEMU_EXTRA_ARGS="-device i6300esb -watchdog-action reset" \
		./scripts/test-vm-boot.sh

bsp-image: ## Repackage RustBox rootfs with board kernel + DTB (BOARD=rpi4|rk3588|allwinner|riscv64)
	./scripts/pack-bsp-image.sh

vm-run: ## Boot built VM image in QEMU (BOOT_MODE=uefi|direct, ARCH=arm64|amd64, optional CLOUD_INIT_IMG)
	ARCH="$(ARCH)" DIST_DIR="$(DIST_DIR)" BOOT_MODE="$(BOOT_MODE)" \
	VM_MEM="$(VM_MEM)" VM_CPUS="$(VM_CPUS)" SSH_PORT="$(SSH_PORT)" \
	CLOUD_INIT_IMG="$(CLOUD_INIT_IMG)" \
		./scripts/run-vm.sh

vm-test: ## Run headless QEMU boot & clean poweroff smoke test (BOOT_MODE=uefi|direct)
	ARCH="$(ARCH)" DIST_DIR="$(DIST_DIR)" BOOT_MODE="$(BOOT_MODE)" \
	VM_MEM="$(VM_MEM)" VM_CPUS="$(VM_CPUS)" SSH_PORT=0 \
		./scripts/test-vm-boot.sh

vm-clean: ## Remove generated VM image artifacts (DIST_DIR)
	rm -rf "$(DIST_DIR)"

##@ Docker

docker-build: ## Build FROM scratch Docker image (IMAGE_NAME:IMAGE_TAG, respects FEATURES/NO_DEFAULT_FEATURES)
	$(DOCKER) build \
		--target "$(DOCKER_TARGET)" \
		--build-arg "FEATURES=$(FEATURES)" \
		--build-arg "NO_DEFAULT_FEATURES=$(NO_DEFAULT_FEATURES)" \
		--build-arg "RUSTBOX_GIT_SHA=$$(git rev-parse --short HEAD 2>/dev/null || true)" \
		-t airdb/"$(IMAGE_NAME):$(IMAGE_TAG)" .

docker-build-init: ## Build FROM scratch Docker image with /sbin/init as PID 1 ENTRYPOINT
	@$(MAKE) docker-build DOCKER_TARGET=init IMAGE_TAG=init

docker-run: ## Run an interactive shell inside the built Docker image
	$(DOCKER) run --rm -it airdb/"$(IMAGE_NAME):$(IMAGE_TAG)"

docker-run-init: ## Boot rustbox-init as PID 1 inside a Docker container
	$(DOCKER) run --rm -it airdb/"$(IMAGE_NAME):init"

compose-build: ## Build all default Docker Compose services (respects IMAGE_NAME/IMAGE_TAG)
	IMAGE_NAME="$(IMAGE_NAME)" IMAGE_TAG="$(IMAGE_TAG)" \
	RUSTBOX_GIT_SHA="$${RUSTBOX_GIT_SHA:-$$(git rev-parse --short HEAD 2>/dev/null || true)}" \
		$(COMPOSE) build

compose-buildx: ## Build multi-arch (amd64 + arm64) images via buildx bake (no push, e.g. IMAGE_TAG=0.1.0 make compose-buildx)
	IMAGE_NAME="$(IMAGE_NAME)" IMAGE_TAG="$(IMAGE_TAG)" \
	RUSTBOX_GIT_SHA="$${RUSTBOX_GIT_SHA:-$$(git rev-parse --short HEAD 2>/dev/null || true)}" \
		$(DOCKER) buildx bake -f docker-compose.yaml rustbox rustbox-init

compose-push: ## Build and push multi-arch (amd64 + arm64) images via buildx bake (e.g. IMAGE_TAG=0.1.0 make compose-push)
	IMAGE_NAME="$(IMAGE_NAME)" IMAGE_TAG="$(IMAGE_TAG)" \
	RUSTBOX_GIT_SHA="$${RUSTBOX_GIT_SHA:-$$(git rev-parse --short HEAD 2>/dev/null || true)}" \
		$(DOCKER) buildx bake -f docker-compose.yaml rustbox rustbox-init --push

compose-up: ## Start rustbox-init as PID 1 via Docker Compose
	$(COMPOSE) up rustbox-init

compose-down: ## Stop and remove Docker Compose containers
	$(COMPOSE) down

compose-shell: ## Launch an interactive RustBox shell via Docker Compose
	$(COMPOSE) run --rm rustbox

compose-init: ## Launch an interactive rustbox-init PID 1 container via Docker Compose
	$(COMPOSE) run --rm rustbox-init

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
	@echo "  IMAGE_NAME=$(IMAGE_NAME) IMAGE_TAG=$(IMAGE_TAG) DOCKER_TARGET=$(DOCKER_TARGET)"
	@echo "  ARCH=$(ARCH) (arm64|amd64, auto-detected if empty) DIST_DIR=$(DIST_DIR) BOOT_MODE=$(BOOT_MODE) (uefi|direct)"
	@echo "  ESP_MB=$(ESP_MB) ROOTFS_MB=$(ROOTFS_MB) VM_MEM=$(VM_MEM) VM_CPUS=$(VM_CPUS) SSH_PORT=$(SSH_PORT)"
	@echo ""
	@awk 'BEGIN {FS = ":.*##"} \
		/^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) } \
		/^[a-zA-Z0-9_-]+:.*##/ { printf "  \033[36m%-16s\033[0m %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
