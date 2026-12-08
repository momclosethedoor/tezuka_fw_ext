################################################################################
#
# board-fpga -- extract FPGA bitstream for the target board
#
################################################################################

BOARD_FPGA_VERSION = 1.0
BOARD_FPGA_PROJECT = $(call qstrip,$(BR2_PACKAGE_BOARD_FPGA_PROJECT))
BOARD_FPGA_SITE = $(BR2_EXTERNAL_PLUTOSDR_PATH)/board/tezuka/$(call qstrip,$(BR2_PACKAGE_BOARD_FPGA_BOARD))/bitstream
BOARD_FPGA_SITE_METHOD = local
BOARD_FPGA_INSTALL_IMAGES = YES
BOARD_FPGA_INSTALL_TARGET = NO

ifneq ($(filter %.bit,$(BOARD_FPGA_PROJECT)),)
BOARD_FPGA_SOURCE = $(BOARD_FPGA_PROJECT)
define BOARD_FPGA_INSTALL_IMAGES_CMDS
	cp -f $(@D)/$(BOARD_FPGA_SOURCE) $(BINARIES_DIR)/system_top.bit
endef
else
BOARD_FPGA_SOURCE = $(BOARD_FPGA_PROJECT).xsa
define BOARD_FPGA_INSTALL_IMAGES_CMDS
	$(UNZIP) -o $(@D)/$(BOARD_FPGA_SOURCE) system_top.bit -d $(@D)
	cp -f $(@D)/system_top.bit $(BINARIES_DIR)
endef
endif

$(eval $(generic-package))
