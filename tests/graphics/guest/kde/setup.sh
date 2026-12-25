#!/bin/sh
# graphics/desktop's KDE guest is the desktop benchmark's disk (tools/bench/desktop) with this folder and the graphics guests' Mesa as
# /run/de-harness. Before the login (de-setup.service): that Mesa for every program, with Venus the only Vulkan driver, so that no software
# renderer can answer. It goes over Debian's: KWin has a file capability and ignores LD_LIBRARY_PATH, and an ldconfig here would race systemd's own
# (ldconfig.service), after which KWin sometimes ran on Debian's Mesa and its screen stayed off.
H=/run/de-harness
if [ -e $H/mesa.tar.zst ]; then     # without it: Debian as installed (graphics/desktop-stock)
tar -C / --zstd -xf $H/mesa.tar.zst; cp -a /opt/mesa/lib/. /usr/lib/x86_64-linux-gnu/
rm -rf /usr/share/vulkan/icd.d; mkdir -p /usr/share/vulkan/icd.d; cp /opt/mesa/share/vulkan/icd.d/virtio_icd*.json /usr/share/vulkan/icd.d/
echo 'MESA_LOADER_DRIVER_OVERRIDE=zink' >> /etc/environment
fi
mkdir -p /home/de/.config; printf '[Daemon]\nAutolock=false\nLockOnResume=false\nTimeout=0\n' > /home/de/.config/kscreenlockerrc; chown -R de:de /home/de/.config
