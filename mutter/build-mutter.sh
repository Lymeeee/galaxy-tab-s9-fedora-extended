#!/bin/bash
# SPDX-License-Identifier: MIT
#
# Rebuild Fedora 44's mutter 50.6 with built-in DSI OLED sysfs-HBM EDR (HDR)
# support for the Galaxy Tab S9 (ANA38407).
set -euxo pipefail

srpm_url=https://kojipkgs.fedoraproject.org/packages/mutter/50.6/2.fc44/src/mutter-50.6-2.fc44.src.rpm
patch=/work/mutter/gts9wifi-mutter-edr.patch
out=/work/out-mutter

dnf -y install rpm-build dnf5-plugins curl bzip2 tar findutils git-core

curl -fsSL -o /tmp/mutter.src.rpm "$srpm_url"
rpm -i /tmp/mutter.src.rpm
dnf -y builddep /root/rpmbuild/SPECS/mutter.spec

cp "$patch" /root/rpmbuild/SOURCES/
spec=/root/rpmbuild/SPECS/mutter.spec
sed -i '/^Patch:/a Patch99:       gts9wifi-mutter-edr.patch' "$spec"
sed -i 's/^Release:.*/Release:       2%{?dist}.gts9wifi4/' "$spec"

rpmbuild -bb --nocheck "$spec"

mkdir -p "$out"
for pattern in 'mutter-[0-9]*.aarch64.rpm' 'mutter-common-[0-9]*.noarch.rpm'; do
	cp /root/rpmbuild/RPMS/*/$pattern "$out"/ 2>/dev/null || true
done
(cd "$out" && sha256sum *.rpm > MUTTER-SHA256SUMS)
ls -l "$out"
