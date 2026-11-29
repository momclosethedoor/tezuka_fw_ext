# The AXI identity and reset registers remain readable while SDR is in reset.
# Zefir publishes OBS_READY atomically after prepare, rebind and calibration.
# Other Nano overlays using the legacy video service have no Zefir preparer.
goofy_video_ready() {
	if [ -f /usr/libexec/zefir/prepare-r3.sh ]; then
		local phase
		[ -r /tmp/pl-uart-obs-session/phase ] &&
			IFS= read -r phase </tmp/pl-uart-obs-session/phase &&
			[ "$phase" = OBS_READY ] || return 1
	fi
	[ "$(devmem 0x7C460000 32)" = 0x6169616D ] &&
		[ "$(devmem 0x7C460008 32)" = 0x00000000 ]
}
