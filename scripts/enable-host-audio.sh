#!/bin/sh
# Switch Intel SST/SOF DSP to legacy HDA (dsp_driver=1) when sof-hda-generic
# lacks a matching machine driver module (e.g., missing snd-soc-skl_hda_dsp.ko).
# Enables speakers/headphones/HDMI; onboard DMICs still need SKL/SOF machine support.
set -eu

for mod in \
    snd_sof_pci_intel_tgl \
    snd_sof_pci_intel_cnl \
    snd_sof_intel_hda_generic \
    snd_sof_intel_hda_common \
    snd_sof_intel_hda \
    snd_sof_pci \
    snd_sof \
    snd_hda_intel \
    snd_intel_dspcfg
do
    modprobe -r "$mod" 2>/dev/null || true
done

modprobe snd_intel_dspcfg dsp_driver=1
modprobe snd_hda_intel

cat /proc/asound/cards || true
ls -la /dev/snd || true
