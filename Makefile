# mpradio build entry point. Run inside the dev container:  tools/dev.sh make <target>
#
#   make test        host unit/integration tests
#   make arm         static ARMv6 binary (Pi 1/Zero) -> target/$(ARM_TARGET)/release/mpradio
#   make update      signed update file for installed radios -> .build/mpradio-update.mpu
#                    (needs the release key: MPRADIO_SIGNING_KEY)
#   make image       full SD card image -> .build/output/images/sdcard.img
#   make br-menuconfig / br-linux-menuconfig / br-savedefconfig

BR_VERSION  := 2026.02.3
BR_DIR      := $(CURDIR)/.build/buildroot-$(BR_VERSION)
BR_OUT      := $(CURDIR)/.build/output
BR_EXT      := $(CURDIR)/buildroot-ext
BR_DEFCONFIG ?= mpradio_armv6_defconfig
ARM_TARGET  ?= arm-unknown-linux-musleabihf
export BR2_DL_DIR := $(CURDIR)/.build/dl

BR_MAKE = $(MAKE) -C $(BR_DIR) O=$(BR_OUT) BR2_EXTERNAL=$(BR_EXT)

.PHONY: test arm lint image update br-config br-menuconfig br-linux-menuconfig br-savedefconfig

test:
	cargo test --workspace

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings

arm:
	cargo build --release --target $(ARM_TARGET) -p mpradio

# Oldest image this mpradio runs on: raise it when it needs something new from the system.
MIN_IMAGE ?= 2.1.0
VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)

update: arm
	mkdir -p .build
	cargo run -q -p mpradio-update -- pack target/$(ARM_TARGET)/release/mpradio $(VERSION) arm $(MIN_IMAGE) \
		.build/mpradio-update.mpu
	echo '{"version":"$(VERSION)"}' > .build/mpradio-update.json

$(BR_DIR)/Makefile:
	mkdir -p $(CURDIR)/.build
	curl -sSfL https://buildroot.org/downloads/buildroot-$(BR_VERSION).tar.xz | tar xJ -C $(CURDIR)/.build

$(BR_OUT)/.config: $(BR_DIR)/Makefile $(BR_EXT)/configs/$(BR_DEFCONFIG)
	$(BR_MAKE) $(BR_DEFCONFIG)

br-config: $(BR_OUT)/.config

image: arm br-config
	$(BR_MAKE)
	@echo "Image: $(BR_OUT)/images/sdcard.img"

br-menuconfig: br-config
	$(BR_MAKE) menuconfig
br-linux-menuconfig: br-config
	$(BR_MAKE) linux-menuconfig
br-savedefconfig: br-config
	$(BR_MAKE) savedefconfig BR2_DEFCONFIG=$(BR_EXT)/configs/$(BR_DEFCONFIG)
