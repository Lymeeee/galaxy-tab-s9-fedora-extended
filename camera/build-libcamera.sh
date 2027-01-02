#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Rebuild Fedora's libcamera 0.7.2 with the software-ISP fixes from the
# Galaxy Tab S9 Ultra port (agcarbajo/ubuntu-galaxy-tab-s9-ultra):
#   - HI1337 black-level and analogue-gain helpers (libipa camera sensor helper)
#   - grey-world AWB + neutral CCM tuning file for "hi1337-gts9u"
#   - contrast-detect autofocus for the DW9808 VCM in the simple IPA
#   - per-frame statistics (with a delay-aware AGC update interval) so
#     brightness and autofocus converge at the full frame rate
#   - CAMSS link reset before configuring a different camera
#   - separate CSID/VFE paths per CAMSS camera so front and rear streams
#     can run concurrently
#   - exclude clipped highlights from the grey-world AWB statistics
#   - gentler contrast AF (fewer steps, longer settle, rare small probe)
# One combined, rebased patch is applied through the Fedora spec so the IPA
# keeps being signed by the package build.
set -euxo pipefail

srpm_url=https://kojipkgs.fedoraproject.org/packages/libcamera/0.7.2/6.fc45/src/libcamera-0.7.2-6.fc45.src.rpm
patch=/work/camera/gts9wifi-libcamera-0.7.2.patch
patch2=/work/camera/gts9wifi-libcamera-camss-concurrent.patch
patch3=/work/camera/gts9wifi-libcamera-awb-unclipped.patch
patch4=/work/camera/gts9wifi-libcamera-af-gentle.patch
patch5=/work/camera/gts9wifi-libcamera-clean-sizes.patch
patch6=/work/camera/gts9wifi-libcamera-argb-only.patch
patch7=/work/camera/gts9wifi-libcamera-denoise-awb.patch
patch8=/work/camera/gts9wifi-libcamera-isp-tuning.patch
patch9=/work/camera/gts9wifi-libcamera-pro-isp.patch
patch10=/work/camera/gts9wifi-libcamera-stability.patch
patch11=/work/camera/gts9wifi-libcamera-oem-color.patch
patch12=/work/camera/gts9wifi-libcamera-multipass-gpu-isp.patch
patch13=/work/camera/gts9wifi-libcamera-awb-tnr.patch
patch14=/work/camera/gts9wifi-libcamera-fix-croptex-lifetime.patch
patch15=/work/camera/gts9wifi-libcamera-front-ldc.patch
patch16=/work/camera/gts9wifi-libcamera-smooth-af-awb.patch
out=/work/out-camera

dnf -y install rpm-build dnf5-plugins curl bzip2 tar findutils

curl -fsSL -o /tmp/libcamera.src.rpm "$srpm_url"
rpm -i --nosignature /tmp/libcamera.src.rpm
dnf -y builddep /root/rpmbuild/SPECS/libcamera.spec

cp "$patch" "$patch2" "$patch3" "$patch4" "$patch5" "$patch6" "$patch7" "$patch8" "$patch9" "$patch10" "$patch11" "$patch12" "$patch13" "$patch14" "$patch15" "$patch16" /root/rpmbuild/SOURCES/
spec=/root/rpmbuild/SPECS/libcamera.spec
sed -i '/^Patch02:/a Patch03: gts9wifi-libcamera-0.7.2.patch' "$spec"
sed -i '/^Patch03:/a Patch04: gts9wifi-libcamera-camss-concurrent.patch' "$spec"
sed -i '/^Patch04:/a Patch05: gts9wifi-libcamera-awb-unclipped.patch' "$spec"
sed -i '/^Patch05:/a Patch06: gts9wifi-libcamera-af-gentle.patch' "$spec"
sed -i '/^Patch06:/a Patch07: gts9wifi-libcamera-clean-sizes.patch' "$spec"
sed -i '/^Patch07:/a Patch08: gts9wifi-libcamera-argb-only.patch' "$spec"
sed -i '/^Patch08:/a Patch09: gts9wifi-libcamera-denoise-awb.patch' "$spec"
sed -i '/^Patch09:/a Patch10: gts9wifi-libcamera-isp-tuning.patch' "$spec"
sed -i '/^Patch10:/a Patch11: gts9wifi-libcamera-pro-isp.patch' "$spec"
sed -i '/^Patch11:/a Patch12: gts9wifi-libcamera-stability.patch' "$spec"
sed -i '/^Patch12:/a Patch13: gts9wifi-libcamera-oem-color.patch' "$spec"
sed -i '/^Patch13:/a Patch14: gts9wifi-libcamera-multipass-gpu-isp.patch' "$spec"
sed -i '/^Patch14:/a Patch15: gts9wifi-libcamera-awb-tnr.patch' "$spec"
sed -i '/^Patch15:/a Patch16: gts9wifi-libcamera-fix-croptex-lifetime.patch' "$spec"
sed -i '/^Patch16:/a Patch17: gts9wifi-libcamera-front-ldc.patch' "$spec"
sed -i '/^Patch17:/a Patch18: gts9wifi-libcamera-smooth-af-awb.patch' "$spec"
sed -i 's/^Release:.*/Release: 7%{?dist}.gts9wifi24/' "$spec"

rpmbuild -bb "$spec"

mkdir -p "$out"
for pattern in 'libcamera-[0-9]*.aarch64.rpm' 'libcamera-ipa-[0-9]*.aarch64.rpm' \
               'libcamera-tools-[0-9]*.aarch64.rpm' 'libcamera-gstreamer-[0-9]*.aarch64.rpm' \
               'libcamera-v4l2-[0-9]*.aarch64.rpm' 'libcamera-qcam-[0-9]*.aarch64.rpm' \
               'python3-libcamera-[0-9]*.aarch64.rpm'; do
	cp /root/rpmbuild/RPMS/aarch64/$pattern "$out"/ 2>/dev/null || true
done
(cd "$out" && sha256sum *.rpm > LIBCAMERA-SHA256SUMS)
ls -l "$out"
