# Generate U-Boot env config fragment with absolute path resolved at build time
define UBOOT_SET_ENV_PATH
    sh "$(BR2_EXTERNAL_PLUTOSDR_PATH)/board/tezuka/common/render-uboot-env.sh" \
        $(if $(findstring /board/tezuka/nano/,$(BR2_TARGET_UBOOT_CONFIG_FRAGMENT_FILES)),nano,other) --config
endef

UBOOT_POST_EXTRACT_HOOKS += UBOOT_SET_ENV_PATH
