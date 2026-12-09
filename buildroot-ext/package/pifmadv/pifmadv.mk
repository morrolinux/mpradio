################################################################################
#
# pifmadv
#
################################################################################

PIFMADV_VERSION = 55533246a5779c5863b67b41ee036aff6542a06b
PIFMADV_SITE = $(call github,miegl,PiFmAdv,$(PIFMADV_VERSION))
PIFMADV_LICENSE = GPL-3.0+
PIFMADV_LICENSE_FILES = LICENSE.md
PIFMADV_DEPENDENCIES = libsndfile libsoxr

# RASPI selects peripheral base and DMA channel at compile time:
# 1 = BCM2835 (Pi 1, Zero, Zero W), 2 = BCM2836/7 (Pi 2, 3, Zero 2 W).
ifeq ($(BR2_ARM_CPU_ARMV6),y)
PIFMADV_RASPI = 1
else
PIFMADV_RASPI = 2
endif

PIFMADV_OBJS = rds waveforms pi_fm_adv fm_mpx control_pipe mailbox

define PIFMADV_BUILD_CMDS
	for f in $(PIFMADV_OBJS); do \
		$(TARGET_CC) $(TARGET_CFLAGS) -O2 -ffast-math -std=gnu99 -Wall -Wno-multichar \
			-DRASPI=$(PIFMADV_RASPI) -c $(@D)/src/$$f.c -o $(@D)/src/$$f.o || exit 1; \
	done
	$(TARGET_CC) $(TARGET_LDFLAGS) -o $(@D)/src/pi_fm_adv \
		$(addprefix $(@D)/src/,$(addsuffix .o,$(PIFMADV_OBJS))) -lm -lsndfile -lsoxr
endef

define PIFMADV_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(@D)/src/pi_fm_adv $(TARGET_DIR)/usr/bin/pi_fm_adv
endef

$(eval $(generic-package))
