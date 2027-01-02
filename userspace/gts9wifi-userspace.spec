%define debug_package %{nil}

Name:           gts9wifi-userspace
Version:        0.18.46
Release:        1%{?dist}
Summary:        Galaxy Tab S9 Wi-Fi device controls, updates and GNOME integration
License:        MIT and GPL-3.0-only
URL:            https://github.com/Lymeeee/galaxy-tab-s9-fedora-extended
BuildArch:      aarch64
Source0:        %{name}-%{version}.tar.gz
Source1:        gts9-cpuinfo.c
BuildRequires:  systemd-rpm-macros
BuildRequires:  gcc
BuildRequires:  rust
BuildRequires:  cargo
BuildRequires:  glib2-devel
BuildRequires:  libgtop2-devel
BuildRequires:  checkpolicy
BuildRequires:  policycoreutils
Requires:       glib2
Requires:       gnome-shell
Requires:       gnome-control-center
Requires:       NetworkManager
Requires:       wpa_supplicant
Requires:       bash
Requires:       cpio
Requires:       curl
Requires:       python3
Requires:       python3-rpm
Requires:       unzip
Requires:       util-linux
Requires:       dtc
Requires:       libcap
Requires:       iw
Requires:       systemd
Requires:       polkit
Requires:       alsa-utils
Requires:       plymouth
Requires:       irqbalance
Requires:       plymouth-plugin-script
Requires:       python3-gobject
Requires:       libgudev
Requires:       gtk4
Requires:       libadwaita
Requires:       libwacom-data
Requires:       bluez
Requires:       chrony
Requires:       zram-generator
Requires:       earlyoom
Requires:       pipewire-module-filter-chain-lv2
Requires:       lv2-calf-plugins
Requires:       tuned-ppd

%description
Tab9 Extras GNOME Shell extension (v6), the gts9wifi device-control helper
with charge limit/bypass, charger udev permissions, the Wi-Fi background
scan dispatcher and the gts9wifi-update tool (userspace RPM install,
versionlock, kernel boot-bundle self-flash and rollback, and the rebuilt
ffmpeg-free codec packages).  Imported from the
ygecesefa/gts9wifi-ubuntu-port userspace and adapted for Fedora.

The proprietary V37 keyboard firmware is not part of this package; install
stm32_gts9family.bin into /lib/firmware/keyboard_stm/ separately.

%prep
%setup -q

%build
cargo build --release --offline --manifest-path gts9d/Cargo.toml
gcc %{optflags} -fPIC -shared -Wall -Wextra -o libgts9-cpuinfo.so %{SOURCE1} \
    $(pkg-config --cflags glib-2.0 libgtop-2.0) \
    $(pkg-config --libs glib-2.0) -ldl
checkmodule -M -m -o gts9wifi.mod selinux/gts9wifi.te
semodule_package -o gts9wifi.pp -m gts9wifi.mod -f selinux/gts9wifi.fc

%install
rm -rf %{buildroot}
mkdir -p %{buildroot}
cp -a . %{buildroot}/
rm -f %{buildroot}/libgts9-cpuinfo.so \
      %{buildroot}/gts9wifi.mod %{buildroot}/gts9wifi.pp
rm -rf %{buildroot}/selinux %{buildroot}/gts9d
install -d %{buildroot}%{_libexecdir} %{buildroot}%{_bindir} %{buildroot}%{_prefix}/lib/systemd/system-sleep
install -m 0755 gts9d/target/release/gts9d %{buildroot}%{_libexecdir}/gts9d
ln -sf ../libexec/gts9d %{buildroot}%{_bindir}/gts9ctl
ln -sf ../libexec/gts9d %{buildroot}%{_bindir}/gts9wifi-power
ln -sf gts9d %{buildroot}%{_libexecdir}/gts9wifi-device-control
ln -sf gts9d %{buildroot}%{_libexecdir}/gts9wifi-privileged
ln -sf gts9d %{buildroot}%{_libexecdir}/gts9wifi-spen-button
ln -sf gts9d %{buildroot}%{_libexecdir}/gts9wifi-rtc-time
ln -sf gts9d %{buildroot}%{_libexecdir}/gts9wifi-suspend-charge-guard
ln -sf /usr/libexec/gts9d %{buildroot}%{_prefix}/lib/systemd/system-sleep/gts9wifi-charge-resume
install -d %{buildroot}%{_libdir}/gts9wifi
install -m 0755 libgts9-cpuinfo.so %{buildroot}%{_libdir}/gts9wifi/libgts9-cpuinfo.so
install -d %{buildroot}%{_datadir}/gts9wifi/selinux
install -m 0644 gts9wifi.pp %{buildroot}%{_datadir}/gts9wifi/selinux/gts9wifi.pp

%post
install -d /var/lib/gts9wifi >/dev/null 2>&1 || :
if command -v semodule >/dev/null 2>&1; then
    _sel_pp="%{_datadir}/gts9wifi/selinux/gts9wifi.pp"
    _sel_stamp="/var/lib/gts9wifi/selinux-policy.sha256"
    _sel_hash="$(sha256sum "$_sel_pp" 2>/dev/null | awk '{print $1}')"
    _sel_old="$(cat "$_sel_stamp" 2>/dev/null || :)"
    if [ "${1:-1}" -eq 1 ] || [ -z "$_sel_hash" ] || [ "$_sel_hash" != "$_sel_old" ]; then
        if semodule -i "$_sel_pp" >/dev/null 2>&1; then
            [ -n "$_sel_hash" ] && printf '%s\n' "$_sel_hash" > "$_sel_stamp"
            for path in /run/gts9wifi-fingerprint /run/gts9wifi-fingerprint-ui \
                        /var/lib/gts9wifi/fingerprint; do
                [ -e "$path" ] && restorecon -RF "$path" >/dev/null 2>&1 || :
            done
            [ -e /dev/esfp0 ] && restorecon -F /dev/esfp0 >/dev/null 2>&1 || :
            [ -e /dev/tee0 ] && restorecon -F /dev/tee0 >/dev/null 2>&1 || :
            [ -e /dev/k250a ] && restorecon -F /dev/k250a >/dev/null 2>&1 || :
            # A fresh image boots permissive, relabels the tree, then reboots.
            # Only switch to enforcing once that relabel is done and the module
            # is loaded; the stamp keeps a later manual revert intact.
            if selinuxenabled 2>/dev/null && [ ! -e /.autorelabel ] \
                   && [ ! -e /var/lib/gts9wifi/selinux-enforcing ] \
                   && grep -q '^SELINUX=permissive' /etc/selinux/config; then
                sed -i 's/^SELINUX=.*/SELINUX=enforcing/' /etc/selinux/config
                touch /var/lib/gts9wifi/selinux-enforcing
                echo "SELinux will run enforcing from the next boot" >&2
            fi
        else
            echo "warning: could not load the gts9wifi SELinux policy" >&2
        fi
    fi
fi
glib-compile-schemas %{_datadir}/glib-2.0/schemas >/dev/null 2>&1 || :
if command -v dconf >/dev/null 2>&1; then
    dconf update >/dev/null 2>&1 || :
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database %{_datadir}/applications >/dev/null 2>&1 || :
fi
# Only reload/trigger udev rules on fresh install or when our rules changed,
# avoiding synthetic block/power_supply uevent storms on minor upgrades.
_udev_stamp="/var/lib/gts9wifi/udev-rules.sha256"
_udev_hash="$(sha256sum %{_udevrulesdir}/*gts9wifi*.rules 2>/dev/null | sha256sum | awk '{print $1}')"
_udev_old="$(cat "$_udev_stamp" 2>/dev/null || :)"
if [ "${1:-1}" -eq 1 ] || [ -z "$_udev_hash" ] || [ "$_udev_hash" != "$_udev_old" ]; then
    udevadm control --reload-rules >/dev/null 2>&1 || :
    udevadm trigger --subsystem-match=platform --sysname-match=1d84000.ufshc >/dev/null 2>&1 || :
    udevadm trigger --subsystem-match=block >/dev/null 2>&1 || :
    udevadm trigger --subsystem-match=power_supply >/dev/null 2>&1 || :
    udevadm trigger --subsystem-match=i2c --attr-match=name=sm5714 >/dev/null 2>&1 || :
    udevadm trigger --subsystem-match=i2c --attr-match=name=sm5440 >/dev/null 2>&1 || :
    [ -n "$_udev_hash" ] && printf '%s\n' "$_udev_hash" > "$_udev_stamp"
fi
# 0.17.2: double-tap-to-wake was removed from the kernel driver.
rm -f /usr/lib/udev/rules.d/71-gts9wifi-touchscreen-perms.rules
# 0.18.4: gts9wifi.repo (priority=10) handles port package precedence
# natively in DNF5; drop stale per-component versionlock files and refresh
# gts9wifi-protect excludes if enabled.
rm -f %{_datadir}/gts9wifi/versionlock.d/*.list >/dev/null 2>&1 || :
if [ -x %{_libexecdir}/gts9wifi-protect ] && [ "$(%{_libexecdir}/gts9wifi-protect status 2>/dev/null)" = protected ]; then
    %{_libexecdir}/gts9wifi-protect on >/dev/null 2>&1 || :
fi
# 0.17.123: restore Wacom WEZ01 wakeup if 0.17.122 disabled it so
# keyboard folio lid-open wake works immediately without rebooting.
for w in /sys/bus/i2c/drivers/w90xx/*/power/wakeup; do
    if [ -w "$w" ] && [ "$(cat "$w" 2>/dev/null)" != "enabled" ]; then
        echo enabled > "$w" 2>/dev/null || :
    fi
done
systemctl daemon-reload >/dev/null 2>&1 || :
if command -v systemd-tmpfiles >/dev/null 2>&1; then
    systemd-tmpfiles --create 90-gts9wifi-thp.conf >/dev/null 2>&1 || :
fi
if [ ! -e /var/lib/gts9wifi/legacy-units-retired-v1 ]; then
    # The dynpart mount units depend on a mapper device unit this kernel never
    # creates; mount the mapper directly from the userspace helper instead.
    systemctl disable vendor.mount vendor-dsp.mount vendor-firmware_mnt.mount \
        >/dev/null 2>&1 || :
    systemctl stop vendor.mount vendor-dsp.mount vendor-firmware_mnt.mount \
        >/dev/null 2>&1 || :
    systemctl reset-failed vendor.mount vendor-dsp.mount \
        vendor-firmware_mnt.mount >/dev/null 2>&1 || :
    # Retire legacy Python/shell daemons & timers superseded by gts9d.
    for old_unit in \
        gts9wifi-hbm-guard.service \
        gts9wifi-charge-guard.timer \
        gts9wifi-charge-guard.service \
        gts9wifi-rtc-anchor.timer \
        gts9wifi-rtc-anchor.service \
        gts9wifi-spen-remote.service \
        gts9wifi-power.service \
        gts9wifi-cover-boot-guard.service \
        gts9wifi-mem-reclaim.service; do
        systemctl disable --now "$old_unit" >/dev/null 2>&1 || :
    done
    # Remove obsolete unowned rootfs DTB reclaim files (superseded by kernel patch
    # 0008; its hardcoded list stripped the CDSP NPU memory-region carveouts).
    rm -f /usr/lib/systemd/system/gts9wifi-mem-reclaim.service \
          /usr/libexec/gts9wifi-mem-reclaim
    systemctl --global disable gts9wifi-charge-mode.service gts9wifi-power-key.service \
        >/dev/null 2>&1 || :
    # Keep NetworkManager and gssproxy off the GDM / user-sessions critical path
    # (this tablet does not mount NFS on boot).
    systemctl disable nfs-client.target NetworkManager-wait-online.service >/dev/null 2>&1 || :
    touch /var/lib/gts9wifi/legacy-units-retired-v1
fi
if [ -x %{_libexecdir}/gts9wifi-android-mounts ] && ! mountpoint -q /vendor 2>/dev/null; then
    %{_libexecdir}/gts9wifi-android-mounts >/dev/null 2>&1 || :
fi
dbus-send --system --type=method_call --dest=org.freedesktop.DBus \
    / org.freedesktop.DBus.ReloadConfig >/dev/null 2>&1 || :
# Always enable the convertible power-key handler (short press locks/blanks,
# long press opens the power menu) and ensure CHASSIS="convertible" so
# gsd-media-keys does not suspend on key-down.
if grep -q '^CHASSIS=' /etc/machine-info 2>/dev/null; then
    grep -q '^CHASSIS="convertible"$' /etc/machine-info 2>/dev/null || \
        sed -i 's/^CHASSIS=.*/CHASSIS="convertible"/' /etc/machine-info
else
    printf 'CHASSIS="convertible"\n' >> /etc/machine-info
fi
systemctl enable --now gts9d.service >/dev/null 2>&1 || :
systemctl try-restart gts9d.service >/dev/null 2>&1 || :
systemctl --global enable gts9d-session.service >/dev/null 2>&1 || :
systemctl enable gts9wifi-bt-provision.service >/dev/null 2>&1 || :
systemctl enable gts9wifi-device-control.service >/dev/null 2>&1 || :
systemctl restart gts9wifi-device-control.service >/dev/null 2>&1 || :
systemctl enable gts9wifi-speaker-protection.service >/dev/null 2>&1 || :
# Stop idle CDSP if 0.18.13/14 booted it without a QNN sleep-vote keeper.
for rp in /sys/class/remoteproc/remoteproc*; do
    [ -r "$rp/name" ] && [ "$(cat "$rp/name" 2>/dev/null)" = "cdsp" ] || continue
    [ "$(cat "$rp/state" 2>/dev/null)" = "running" ] && echo stop > "$rp/state" 2>/dev/null || :
done
systemctl enable gts9wifi-cdsp-firmware.service >/dev/null 2>&1 || :
systemctl restart gts9wifi-cdsp-firmware.service >/dev/null 2>&1 || :
systemctl enable gts9wifi-keyboard-fw.service >/dev/null 2>&1 || :
systemctl enable gts9wifi-nologs.service >/dev/null 2>&1 || :
systemctl enable --now gts9wifi-mem-sleep-deep.service >/dev/null 2>&1 || :
systemctl enable --now gts9wifi-device-name.service >/dev/null 2>&1 || :
systemctl enable gts9wifi-rtc-time.service >/dev/null 2>&1 || :
systemctl enable --now irqbalance.service >/dev/null 2>&1 || :
systemctl enable --now earlyoom.service >/dev/null 2>&1 || :
_earlyoom_stamp="/var/lib/gts9wifi/earlyoom-dropin.sha256"
_earlyoom_hash="$(sha256sum %{_unitdir}/earlyoom.service.d/90-gts9wifi.conf 2>/dev/null | awk '{print $1}')"
_earlyoom_old="$(cat "$_earlyoom_stamp" 2>/dev/null || :)"
if [ "${1:-1}" -eq 1 ] || [ -z "$_earlyoom_hash" ] || [ "$_earlyoom_hash" != "$_earlyoom_old" ]; then
    systemctl try-restart earlyoom.service >/dev/null 2>&1 || :
    [ -n "$_earlyoom_hash" ] && printf '%s\n' "$_earlyoom_hash" > "$_earlyoom_stamp"
fi
# Wire GNOME's native power-profile switcher (tuned-ppd) to the GTS9
# SM8550-AC profiles and only restart tuned-ppd when profiles/config changed.
if [ -d /etc/tuned ]; then
    cat > /etc/tuned/ppd.conf <<'EOF'
[main]
default=balanced
battery_detection=false
sysfs_acpi_monitor=false

[profiles]
power-saver=gts9wifi-powersave
balanced=gts9wifi-balanced
performance=gts9wifi-performance
EOF
fi
systemctl enable --now tuned.service tuned-ppd.service >/dev/null 2>&1 || :
_tuned_stamp="/var/lib/gts9wifi/tuned-profiles.sha256"
_tuned_hash="$(sha256sum /etc/tuned/ppd.conf %{_prefix}/lib/tuned/profiles/gts9wifi-*/* 2>/dev/null | sha256sum | awk '{print $1}')"
_tuned_old="$(cat "$_tuned_stamp" 2>/dev/null || :)"
if [ "${1:-1}" -eq 1 ] || [ -z "$_tuned_hash" ] || [ "$_tuned_hash" != "$_tuned_old" ]; then
    systemctl try-restart tuned-ppd.service >/dev/null 2>&1 || :
    [ -n "$_tuned_hash" ] && printf '%s\n' "$_tuned_hash" > "$_tuned_stamp"
fi
# Keep the PMIC counter continuous; the anchor stores its own UTC relation.
if [ -f /etc/chrony.conf ] && \
   grep -qE '^[[:space:]]*rtcsync[[:space:]]*$' /etc/chrony.conf; then
    sed -i 's/^[[:space:]]*rtcsync[[:space:]]*$/# rtcsync disabled by gts9wifi (PMIC RTC anchor)/' /etc/chrony.conf
    systemctl try-restart chronyd.service >/dev/null 2>&1 || :
fi
if getent group video >/dev/null 2>&1 && command -v usermod >/dev/null 2>&1; then
    while IFS=: read -r account _ uid _; do
        [ "$uid" -ge 1000 ] && [ "$uid" -lt 60000 ] || continue
        id -nG "$account" 2>/dev/null | grep -qw video && continue
        usermod -aG video "$account" >/dev/null 2>&1 || :
    done < /etc/passwd
fi
if [ -x %{_libexecdir}/gts9wifi-wifi-bdf ]; then
    %{_libexecdir}/gts9wifi-wifi-bdf >/dev/null 2>&1 || :
fi
if [ -x %{_libexecdir}/gts9wifi-speaker-routing ]; then
    %{_libexecdir}/gts9wifi-speaker-routing >/dev/null 2>&1 || :
fi
if command -v sysctl >/dev/null 2>&1 && [ -f /etc/sysctl.d/99-gts9wifi-net.conf ]; then
    sysctl -p /etc/sysctl.d/99-gts9wifi-net.conf >/dev/null 2>&1 || :
fi
if command -v alsactl >/dev/null 2>&1; then
    alsactl store >/dev/null 2>&1 || :
fi
if command -v plymouth-set-default-theme >/dev/null 2>&1 && \
   [ "$(plymouth-set-default-theme 2>/dev/null)" != "gts9wifi" ]; then
    plymouth-set-default-theme gts9wifi >/dev/null 2>&1 || :
fi
# Older rootfs tarballs (and TWRP's tar) dropped security.capability; re-apply
# once per system so newuidmap/newgidmap work without rescanning the full RPM
# database on every userspace upgrade.
if [ ! -e /var/lib/gts9wifi/filecaps-repaired ]; then
    if command -v getcap >/dev/null 2>&1 && [ -f /usr/bin/newuidmap ] && \
       getcap /usr/bin/newuidmap 2>/dev/null | grep -q cap_setuid; then
        touch /var/lib/gts9wifi/filecaps-repaired
    elif command -v rpm >/dev/null 2>&1 && command -v setcap >/dev/null 2>&1; then
        rpm -qa --qf '[%%{FILENAMES} %%{FILECAPS}\n]' 2>/dev/null |
        while read -r cap_path cap_value; do
            case "$cap_value" in
                cap_*) ;;
                *) continue ;;
            esac
            [ -f "$cap_path" ] || continue
            setcap "$cap_value" "$cap_path" >/dev/null 2>&1 || :
        done
        touch /var/lib/gts9wifi/filecaps-repaired
    fi
fi

%postun
if [ "$1" = 0 ] && command -v semodule >/dev/null 2>&1; then
    semodule -r gts9wifi >/dev/null 2>&1 || :
    rm -f /var/lib/gts9wifi/selinux-policy.sha256 \
          /var/lib/gts9wifi/udev-rules.sha256 \
          /var/lib/gts9wifi/tuned-profiles.sha256 \
          /var/lib/gts9wifi/earlyoom-dropin.sha256
fi
glib-compile-schemas %{_datadir}/glib-2.0/schemas >/dev/null 2>&1 || :
if command -v dconf >/dev/null 2>&1; then
    dconf update >/dev/null 2>&1 || :
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database %{_datadir}/applications >/dev/null 2>&1 || :
fi
systemctl daemon-reload >/dev/null 2>&1 || :
if [ "$1" = 0 ]; then
    systemctl disable --now gts9d.service >/dev/null 2>&1 || :
    systemctl --global disable gts9d-session.service >/dev/null 2>&1 || :
    systemctl disable gts9wifi-bt-provision.service >/dev/null 2>&1 || :
    systemctl disable gts9wifi-device-control.service >/dev/null 2>&1 || :
    systemctl disable gts9wifi-cdsp-firmware.service >/dev/null 2>&1 || :
    systemctl disable gts9wifi-keyboard-fw.service >/dev/null 2>&1 || :
    systemctl disable --now gts9wifi-nologs.service >/dev/null 2>&1 || :
    systemctl disable --now gts9wifi-mem-sleep-deep.service >/dev/null 2>&1 || :
    systemctl disable --now gts9wifi-device-name.service >/dev/null 2>&1 || :
    systemctl disable --now gts9wifi-rtc-time.service >/dev/null 2>&1 || :
fi
if [ "$1" = 0 ] && command -v plymouth-set-default-theme >/dev/null 2>&1; then
    plymouth-set-default-theme spinner >/dev/null 2>&1 || :
fi

%files
%{_bindir}/gts9wifi-update
%{_bindir}/gts9wifi-settings
%{_bindir}/gts9ctl
%{_bindir}/gts9wifi-power
%{_prefix}/local/bin/gnome-control-center
%attr(0755, root, root) %{_prefix}/local/bin/dnf
%{_libdir}/gts9wifi/libgts9-cpuinfo.so
%{_datadir}/applications/gts9wifi-settings.desktop
%{_datadir}/icons/hicolor/scalable/apps/gts9wifi-settings.svg
%{_datadir}/libwacom/samsung-gts9wifi-spen.tablet
%{_datadir}/libwacom/samsung-gts9wifi-spen.stylus
%dir %{_datadir}/gnome-shell/extensions/galaxy-tab-extension@tabs9linux
%{_datadir}/gnome-shell/extensions/galaxy-tab-extension@tabs9linux/*
%config %{_sysconfdir}/dconf/profile/gdm
%config %{_sysconfdir}/dconf/db/gdm.d/99-galaxy-tab-extension
%config %{_sysconfdir}/dconf/db/gdm.d/locks/99-galaxy-tab-extension
%config(noreplace) %{_sysconfdir}/yum.repos.d/gts9wifi.repo
%config %{_sysconfdir}/fonts/conf.d/65-gts9wifi-cjk-fallback.conf
%{_datadir}/glib-2.0/schemas/org.gnome.shell.extensions.gts9wifi.gschema.xml
%{_datadir}/glib-2.0/schemas/99-gts9wifi.gschema.override
%dir %{_datadir}/gts9wifi
%dir %{_datadir}/gts9wifi/selinux
%{_datadir}/gts9wifi/selinux/gts9wifi.pp
%dir %{_datadir}/gts9wifi/versionlock.d
%{_datadir}/gts9wifi/versionlock.d/README
%dir %{_datadir}/plymouth/themes/gts9wifi
%{_datadir}/plymouth/themes/gts9wifi/*
%{_libexecdir}/gts9d
%{_libexecdir}/gts9wifi-device-control
%{_libexecdir}/gts9wifi-panel-coldboot-check
%{_libexecdir}/gts9wifi-bt-provision
%{_libexecdir}/gts9wifi-spen-button
%{_libexecdir}/gts9wifi-logging
%attr(0755, root, root) %{_libexecdir}/gts9wifi-hardware-toggle
%{_libexecdir}/gts9wifi-camera-resume
%{_libexecdir}/gts9wifi-camera-calib
%{_libexecdir}/gts9wifi-mem-sleep
%attr(0755, root, root) %{_libexecdir}/gts9wifi-ely-office
%{_libexecdir}/gts9wifi-librepods
%attr(0755, root, root) %{_libexecdir}/gts9wifi-wifi-hotspot
%{_libexecdir}/gts9wifi-osu-lazer
%{_libexecdir}/gts9wifi-widevine
%{_libexecdir}/gts9wifi-device-name
%{_libexecdir}/gts9wifi-android-mounts
%{_libexecdir}/gts9wifi-rtc-time
%{_libexecdir}/gts9wifi-keyboard-fw
%{_libexecdir}/gts9wifi-wifi-bdf
%{_libexecdir}/gts9wifi-privileged
%{_libexecdir}/gts9wifi-mirrors
%{_libexecdir}/gts9wifi-protect
%{_libexecdir}/gts9wifi-zh-translations
%{_libexecdir}/gts9wifi-ime
%{_libexecdir}/gts9wifi-speaker-routing
%{_libexecdir}/gts9wifi-speaker-protection
%{_libexecdir}/gts9wifi-sd-uuid-fix
%{_libexecdir}/gts9wifi-sensors-resume
%{_datadir}/dbus-1/system.d/io.github.lymeeee.Gts9wifi.conf
%{_datadir}/polkit-1/actions/io.github.lymeeee.gts9wifi.policy
%dir %{_datadir}/alsa/ucm2/Qualcomm/sm8550/GTS9
%{_datadir}/alsa/ucm2/Qualcomm/sm8550/GTS9/HiFi.conf
%{_datadir}/alsa/ucm2/Qualcomm/sm8550/GTS9/Samsung-Galaxy-Tab-S9.conf
%{_datadir}/alsa/ucm2/conf.d/sm8550/Samsung-Galaxy-Tab-S9.conf
%dir %{_unitdir}/alsa-restore.service.d
%{_unitdir}/alsa-restore.service.d/90-gts9wifi-speaker-routing.conf
%{_userunitdir}/gts9d-session.service
%dir %{_userunitdir}/background.slice.d
%{_userunitdir}/background.slice.d/90-gts9wifi-efficiency.conf
%dir %{_userunitdir}/session.slice.d
%{_userunitdir}/session.slice.d/90-gts9wifi-responsiveness.conf
%dir %{_unitdir}/irqbalance.service.d
%{_unitdir}/irqbalance.service.d/90-gts9wifi-efficiency.conf
%dir %{_unitdir}/earlyoom.service.d
%{_unitdir}/earlyoom.service.d/90-gts9wifi.conf
%dir %{_unitdir}/system.slice.d
%{_unitdir}/system.slice.d/90-gts9wifi-efficiency.conf
%{_udevrulesdir}/72-gts9wifi-power-key.rules
%{_unitdir}/gts9d.service
%{_unitdir}/gts9wifi-bt-provision.service
%{_unitdir}/gts9wifi-device-control.service
%{_unitdir}/gts9wifi-fast-charge-default.service
%{_unitdir}/gts9wifi-speaker-protection.service
%{_unitdir}/gts9wifi-cdsp-firmware.service
%{_unitdir}/gts9wifi-sd-uuid-fix@.service
%{_unitdir}/gts9wifi-charger.target
%{_unitdir}/gts9wifi-charger.service
%attr(0755, root, root) %{_prefix}/lib/systemd/system-generators/gts9wifi-lpcharge-generator
%{_unitdir}/gts9wifi-keyboard-fw.service
%{_unitdir}/gts9wifi-nologs.service
%{_unitdir}/gts9wifi-mem-sleep-deep.service
%{_unitdir}/gts9wifi-device-name.service
%{_unitdir}/gts9wifi-rtc-time.service
%{_prefix}/lib/modules-load.d/90-gts9wifi-rtc.conf
%dir %{_unitdir}/gts9wifi-adsp-boot.service.d
%{_unitdir}/gts9wifi-adsp-boot.service.d/10-gts9wifi-no-delay.conf
%{_unitdir}/gts9wifi-adsp-boot.service.d/30-gts9wifi-fastrpc-owner.conf
%dir %{_unitdir}/iio-sensor-proxy.service.d
%{_unitdir}/iio-sensor-proxy.service.d/10-gts9wifi-ordering.conf
%dir %{_unitdir}/gts9wifi-panel-coldboot-recover.service.d
%{_unitdir}/gts9wifi-panel-coldboot-recover.service.d/10-gts9wifi-fast-path.conf
%{_udevrulesdir}/72-gts9wifi-charger-perms.rules
%{_udevrulesdir}/72-gts9wifi-panel-hbm-perms.rules
%{_udevrulesdir}/72-gts9wifi-npu-flash-perms.rules
%{_udevrulesdir}/60-gts9wifi-sd-uuid.rules
%{_udevrulesdir}/90-gts9wifi-hide-internal.rules
%{_udevrulesdir}/90-gts9wifi-hide-camss-video.rules
%{_udevrulesdir}/90-gts9wifi-usb-pm.rules
%{_udevrulesdir}/90-gts9wifi-ufs-tuning.rules
%{_prefix}/lib/modprobe.d/90-gts9wifi-blacklist-qcrypto.conf
%dir %{_prefix}/lib/systemd/system.conf.d
%{_prefix}/lib/systemd/system.conf.d/90-gts9wifi-glibc-thp.conf
%dir %{_prefix}/lib/systemd/user.conf.d
%{_prefix}/lib/systemd/user.conf.d/90-gts9wifi-glibc-thp.conf
%{_prefix}/lib/environment.d/90-gts9wifi-glibc-thp.conf
%{_prefix}/lib/tmpfiles.d/90-gts9wifi-thp.conf
%config(noreplace) %{_sysconfdir}/profile.d/90-gts9wifi-glibc-thp.sh
%config(noreplace) %{_sysconfdir}/NetworkManager/dispatcher.d/90-gts9wifi-no-bgscan
%config(noreplace) %{_sysconfdir}/NetworkManager/conf.d/90-gts9wifi-powersave.conf
%config(noreplace) %{_sysconfdir}/systemd/zram-generator.conf.d/10-gts9wifi-zstd.conf
%config(noreplace) %{_sysconfdir}/sysctl.d/99-gts9wifi-zram.conf
%config(noreplace) %{_sysconfdir}/sysctl.d/99-gts9wifi-net.conf
%config(noreplace) %{_sysconfdir}/systemd/logind.conf.d/11-gts9wifi-lid-holdoff.conf
%dir %{_sysconfdir}/systemd/system/gts9wifi-android-parts.service.d
%config(noreplace) %{_sysconfdir}/systemd/system/gts9wifi-wait-sensor-proxy.service
%config(noreplace) %{_sysconfdir}/systemd/system/gts9wifi-android-parts.service.d/10-gts9wifi-mounts.conf
%dir %{_sysconfdir}/systemd/system/pd-mapper.service.d
%config(noreplace) %{_sysconfdir}/systemd/system/pd-mapper.service.d/10-gts9wifi-selinux.conf
%dir %{_sysconfdir}/systemd/system/hexagonrpcd-adsp-sensorspd.service.d
%config(noreplace) %{_sysconfdir}/systemd/system/hexagonrpcd-adsp-sensorspd.service.d/20-gts9wifi-selinux.conf
%dir %{_sysconfdir}/systemd/system/hexagonrpcd-adsp-rootpd.service.d
%config(noreplace) %{_sysconfdir}/systemd/system/hexagonrpcd-adsp-rootpd.service.d/10-gts9wifi-selinux.conf
%attr(0755, root, root) %{_libexecdir}/gts9wifi-camera-suspend-pre
%{_libexecdir}/gts9wifi-suspend-charge-guard
%attr(0755, root, root) %{_libexecdir}/gts9wifi-bt-resume
%dir %{_unitdir}/systemd-suspend.service.d
%{_unitdir}/systemd-suspend.service.d/05-gts9wifi-charge-guard.conf
%{_unitdir}/systemd-suspend.service.d/10-gts9wifi-camera-suspend.conf
%{_prefix}/lib/systemd/system-sleep/gts9wifi-camera-suspend
%{_prefix}/lib/systemd/system-sleep/gts9wifi-charge-resume
%attr(0755, root, root) %{_prefix}/lib/systemd/system-sleep/gts9wifi-bt-sleep
%attr(0755, root, root) %{_prefix}/lib/systemd/system-sleep/gts9wifi-speaker-protection
%attr(0755, root, root) %{_prefix}/lib/systemd/system-sleep/gts9wifi-usb-host-resume
%dir %{_datadir}/pipewire
%dir %{_datadir}/pipewire/client.conf.d
%{_datadir}/pipewire/client.conf.d/90-gts9wifi-upmix.conf
%dir %{_datadir}/pipewire/pipewire-pulse.conf.d
%{_datadir}/pipewire/pipewire-pulse.conf.d/90-gts9wifi-upmix.conf
%dir %{_datadir}/pipewire/pipewire.conf.d
%{_datadir}/pipewire/pipewire.conf.d/90-gts9wifi-speaker-eq.conf
%{_datadir}/pipewire/pipewire.conf.d/91-gts9wifi-mic-aec.conf
%dir %{_datadir}/wireplumber
%dir %{_datadir}/wireplumber/scripts
%{_datadir}/wireplumber/scripts/gts9wifi-speaker-volume-guard.lua
%dir %{_datadir}/wireplumber/wireplumber.conf.d
%{_datadir}/wireplumber/wireplumber.conf.d/90-gts9wifi-alsa-headroom.conf
%{_prefix}/lib/firmware/qcom/sm8550/Samsung-Galaxy-Tab-S9-tplg.bin
%dir %{_prefix}/lib/tuned/profiles/gts9wifi-powersave
%{_prefix}/lib/tuned/profiles/gts9wifi-powersave/tuned.conf
%attr(0755, root, root) %{_prefix}/lib/tuned/profiles/gts9wifi-powersave/script.sh
%dir %{_prefix}/lib/tuned/profiles/gts9wifi-balanced
%{_prefix}/lib/tuned/profiles/gts9wifi-balanced/tuned.conf
%attr(0755, root, root) %{_prefix}/lib/tuned/profiles/gts9wifi-balanced/script.sh
%dir %{_prefix}/lib/tuned/profiles/gts9wifi-performance
%{_prefix}/lib/tuned/profiles/gts9wifi-performance/tuned.conf
%attr(0755, root, root) %{_prefix}/lib/tuned/profiles/gts9wifi-performance/script.sh

%changelog
* Sat Jan 02 2027 Lymeeee <mr_xunyu@163.com> - 0.18.46-1
- PipeWire: add optional WebRTC echo-cancellation/NS/AGC virtual mic
  (91-gts9wifi-mic-aec.conf, disabled by default so playback-only sessions
  never trigger the mic-in-use indicator) with toggle in Tab9 Settings and
  gts9wifi-hardware-toggle.
- Audio routing: rotate stereo DMIC MUX0/MUX1 with screen orientation in
  gts9wifi-speaker-routing (even when built-in speakers are locked out).
- gts9d (power/wifi_regdom/daemon): sync Wi-Fi power_save dynamically on
  boot, AC plug/unplug, wlan hot-add, and deep-suspend resume (on for
  battery balanced/powersave, off on AC or performance).
- gts9d (thermal_guard/charge_guard/power): coordinate charging heat with
  skin temperature (Tier 1 drops fast_charge, Tier 2+ engages charge_bypass
  with thermal latch + GPU ceiling cap) and enable kernel power_allocator
  (IPA) on CPU/GPU thermal zones with cooling devices.
- Network & Storage: add 99-gts9wifi-net.conf (TCP BBR + fq pacing) and
  switch internal UFS LUN scheduler from mq-deadline to none.

* Fri Jan 01 2027 Lymeeee <mr_xunyu@163.com> - 0.18.45-1
- galaxy-tab-extension (systemMonitor): restore left inter-button breathing
  room (margin-left: 14px outside the capsule) so neighboring indicators on
  the left are not pulled too close while keeping the right edge flush next
  to Quick Settings (~27px vs 24-25px internal spacing at 1.75x).

* Fri Jan 01 2027 Lymeeee <mr_xunyu@163.com> - 0.18.44-1
- galaxy-tab-extension (systemMonitor): add per-metric visibility toggles
  (system-monitor-show-cpu/ram/swap) in GSettings and prefs.js so CPU, RAM,
  and Swap can each be shown or hidden independently (hiding the panel
  indicator when all three are off). Tighten outer horizontal padding
  (-natural-hpadding: 0px; -minimum-hpadding: 0px; padding: 0) and drop
  per-icon outer margin while keeping 14px box spacing so the widget sits
  tightly beside Quick Settings and neighboring panel indicators.

* Fri Jan 01 2027 Lymeeee <mr_xunyu@163.com> - 0.18.43-1
- gts9wifi-mirrors / gts9wifi-settings: scope mirror switching to system
  Flathub only (USTC or official dl.flathub.org, with backup/restore) and
  leave Fedora/RPM Fusion DNF repositories on default metalink
  auto-selection; reject legacy TUNA mode and avoid touching
  /etc/yum.repos.d or running dnf clean all. Also check both
  rpmfusion-free-release and rpmfusion-nonfree-release and disable the
  RPM Fusion button once both are installed.

* Fri Jan 01 2027 Lymeeee <mr_xunyu@163.com> - 0.18.42-1
- galaxy-tab-extension (systemMonitor): replace RAM icon with a minimal
  solid rounded module with four evenly spaced pins (MIT), widen box
  spacing to 6px (14 logical px total) to match the optical rhythm of
  Quick Settings status icons, and keep non-reactive popup readout rows
  crisp white (#ffffff) instead of dimmed grey.

* Fri Jan 01 2027 Lymeeee <mr_xunyu@163.com> - 0.18.41-1
- galaxy-tab-extension: add an icon-only top-bar system monitor widget
  (systemMonitor.js) using Papirus symbolic CPU/RAM icons (GPL-3.0-only)
  and GNOME Icon Development Kit's swap icon (CC0-1.0), refreshing every
  second via /proc/stat and /proc/meminfo. Icons stay white normally and
  turn orange (#ff7800) when usage reaches configurable GSettings
  thresholds (default 80/80/70%), adjustable in extension preferences.

* Fri Jan 01 2027 Lymeeee <mr_xunyu@163.com> - 0.18.40-1
- gts9wifi-camera-calib: extract OEM ldc11_sw_v2 rational LDC parameters from
  vendor Chromatix blobs, preserve user-tuned ldc* scalars, and default
  ldcEnabled to 0 (the native front lens is already nearly conformal).
- gts9wifi-hardware-toggle: add `camera-front-ldc <0|1>` to atomically toggle
  `ldcEnabled` in hi1337-gts9u-front.yaml.
- gts9wifi-settings: add a "前置相机畸变拉直（LDC）" SwitchRow under the
  camera group in Tab9 Settings.

* Fri Jan 01 2027 Lymeeee <mr_xunyu@163.com> - 0.18.39-1
- zram-generator: raise zram0 from 3686 MiB (lzo-rle) to 7372 MiB (zstd,
  100% usable RAM) for extra cold-page headroom on 7.2 GiB RAM; keep
  mem_limit unset to avoid -ENOMEM swap write errors.
- earlyoom: require and enable earlyoom with a systemd drop-in
  (90-gts9wifi.conf) tuned for 7.2 GiB RAM + 7372 MiB zram (-m 8,4
  -s 20,10 -r 3600), anchored --prefer/--avoid comm regexes targeting
  leaf browser/compiler processes while protecting session/desktop/dnf.
  Leave systemd-oomd running on its default 80%/20s PSI monitor (no
  ManagedOOMSwap) as the backstop for unswappable/GPU spikes.

* Wed Dec 30 2026 Lymeeee <mr_xunyu@163.com> - 0.18.38-1
- Default GNOME locale region (org.gnome.system.locale) to zh_CN.UTF-8 to match
  the rootfs Simplified Chinese default.
- gts9wifi-settings: replace the Simplified Chinese setup action with an
  English (en_US.UTF-8) locale switcher.
- gts9wifi-ely-office & gts9wifi-settings: add one-click ElyOffice aarch64 RPM
  installer/updater under 扩展应用安装, pulling the latest release from
  ELY-Open-Source/ElyOffice.

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.37-1
- gts9wifi-userspace.spec (%post): guard semodule -i, udevadm trigger, and
  tuned-ppd restart with SHA256 stamps so unchanged policy/rules/profiles are
  skipped on routine upgrades (eliminating the ~500 MB RAM spike and multi-second
  SELinux load_policy stall during dnf upgrade); run legacy unit retirement and
  TWRP filecaps repair once per system instead of scanning the entire RPM DB on
  every upgrade.

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.36-1
- gts9wifi-wifi-hotspot & gts9wifi-settings: add one-click Linux Wi-Fi Hotspot
  (GTK4/libadwaita) aarch64 RPM installer/updater under 系统 -> 扩展应用安装,
  pulling the matching Fedora aarch64 RPM from Lymeeee/linux-wifi-hotspot
  Releases.

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.35-1
- gts9wifi-settings: add StartupWMClass=io.github.lymeeee.Gts9wifiSettings to
  gts9wifi-settings.desktop and set Gtk.Window default icon name so GNOME Shell
  matches the running Wayland window to its app icon and Chinese name in the
  dock and overview.

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.34-1
- gts9wifi-settings: streamline UI from 6 tabs into 5 GNOME HIG-aligned pages
  (电源 / 显示 / S Pen / 外设与音频 / 系统). Group everyday hardware controls
  (built-in speaker lockout, flashlight/vibrator, camera) in 外设与音频, fold
  low-frequency speaker EQ/DSP1/debug rows into an Adw.ExpanderRow, and tuck
  one-time app installers, system provisioning/mirrors, and firmware status
  into native Libadwaita navigation subpages (push_subpage).

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.33-1
- gts9d / gts9wifi-settings / UCM2 / PipeWire: add passwordless built-in
  speaker lockout toggle ("禁用内置扬声器（防外放）") in Tab9 Settings
  (配置 -> 应用与音效) via io.github.lymeeee.Gts9wifi D-Bus (GetSpeakerDisabled
  / SetSpeakerDisabled). Disables all four CS35L45 AMP Enable Switches and
  PRIMARY_MI2S_RX mixer, omits the UCM Speaker device, and suppresses
  gts9wifi_speaker_eq + HiFi__Speaker__sink while keeping Bluetooth/USB-C
  headphones and built-in digital microphones working normally.

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.32-1
- gts9d (sys/fs.rs): return None from find_i2c_attr() when the target sysfs
  attribute does not exist, preserving root.exists() semantics for callers.
- galaxy-tab-extension (fingerprintOverlay.js): avoid repeated D-Bus polling
  when DSI-1 is unavailable, guard async DisplayConfig callback after
  disable(), and route DSI-1 recovery through _show() for full capture/icon
  initialization.

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.31-1
- gts9wifi-osu-lazer & gts9wifi-settings: add one-click osu!lazer Fedora 45
  aarch64 RPM installer/updater ("开一把") backed by Lymeeee/osu Releases.
- galaxy-tab-extension (fingerprintOverlay.js): bind the FOD overlay strictly
  to internal connector DSI-1 instead of primaryMonitor and clear stale target
  geometry when DSI-1 is unavailable or after external-display hotplug.

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.30-1
- gts9d / udev / systemd / gts9wifi-settings: resolve SM5714 (-0049), SM5440
  (-0063), SM5714-USBPD (-0033), and Wacom WEZ01 (-0056) sysfs paths and wake
  IRQ names dynamically by I2C driver binding instead of hardcoding bus numbers
  (which shifted from 6-0049/4-0063/7-0033 to 2-0049/0-0063/3-0033 on kernel
  7.4), restoring fast_charge=1 and 45 W PPS direct charging.

* Tue Dec 29 2026 Lymeeee <mr_xunyu@163.com> - 0.18.29-1
- gts9wifi-settings / gts9wifi-hardware-toggle / gts9wifi-speaker-protection:
  add a persistent toggle in Tab9 Settings (配置 -> 应用与音效) to enable or
  disable CS35L45 Halo DSP1 hardware speaker protection. Disabling switches
  all four amps to direct ASP_RX1/ASP_RX2 bypass (preserving current screen
  orientation), unloads DSP1 preload, and skips DSP1 reload on boot/resume.

* Mon Dec 28 2026 Lymeeee <mr_xunyu@163.com> - 0.18.28-1
- pipewire: drop 91-gts9wifi-mic-aec.conf; module-echo-cancel in monitor.mode
  still activates its shared node.group (and the internal DMIC + GNOME mic
  privacy indicator) whenever any audio plays on the built-in speakers. Use
  the raw built-in digital microphone source directly.

* Mon Dec 28 2026 Lymeeee <mr_xunyu@163.com> - 0.18.27-1
- pipewire/91-gts9wifi-mic-aec.conf: move target.object="gts9wifi_speaker_eq"
  from ignored playback.props to sink.props (required when monitor.mode=true)
  and set node.dont-fallback=true on capture.props/sink.props so the internal
  AEC module never monitors Bluetooth/AirPods outputs or keeps the internal
  DMIC running while idle.

* Mon Dec 28 2026 Lymeeee <mr_xunyu@163.com> - 0.18.26-1
- gts9d/spen_remote: scope org.bluez D-Bus match rules to the paired S Pen
  object path namespace (only widening during active pairing), deduplicate
  unchanged BatteryProvider1 updates, replace periodic GetManagedObjects
  polls with direct GATT ReadValue (stopped when docked at 100%, 60s
  charging, 180s undocked), and add Connect() backoff with proximity wake.

* Mon Dec 28 2026 Lymeeee <mr_xunyu@163.com> - 0.18.25-1
- gts9wifi-settings / gts9wifi-update: remove obsolete egoptbds.dat references
  from fingerprint calibration UI and help text (only calib.dat is needed).

* Mon Dec 28 2026 Lymeeee <mr_xunyu@163.com> - 0.18.24-1
- galaxy-tab-extension/fingerprintOverlay: restore 2 painted frames before
  pulsing UI ready on FOD entry to prevent the 1-frame 900 nit white flash,
  while keeping the fast last-release single-TE-frame exit.
- udev/90-gts9wifi-ufs-tuning.rules: drop wb_on write (ufs-qcom does not
  advertise UFSHCD_CAP_WB_EN, avoiding a harmless kernel warning).

* Mon Dec 28 2026 Lymeeee <mr_xunyu@163.com> - 0.18.23-1
- galaxy-tab-extension/fingerprintOverlay: tighten FOD dim-veil entry/exit
  timing to match ana38407's single-frame DD=0 SDR handoff (wait 1 painted
  frame on entry, react early to el721's last-release timestamp, and drop the
  veil after 1 TE frame instead of 16 ms settle + 35 ms slow fade).

* Mon Dec 28 2026 Lymeeee <mr_xunyu@163.com> - 0.18.22-1
- galaxy-tab-extension/fingerprintOverlay: pass through pointer/touch events
  outside the FOD target without cancelling verification when GNOME Settings
  (org.gnome.Settings) is focused in user mode (no modal dialog), avoiding the
  cancel/re-arm loop triggered by GNOME 51's continuous background fingerprint
  identification page.

* Mon Dec 28 2026 Lymeeee <mr_xunyu@163.com> - 0.18.21-1
- gts9d/spen_remote: filter BlueZ Device1 PropertiesChanged to connection/pairing
  keys (ignoring RSSI/ManufacturerData) and ignore unrelated BLE devices during
  idle so nearby BLE beacons cannot cause continuous D-Bus/CPU wakeups.
- speaker audio: route CS35L45 quad-speaker playback through Halo DSP1
  (DACPCM Source = DSP_TX1) with OEM calibration when DSP1 is preloaded and
  automatic fallback to ASP_RX1/ASP_RX2; fix _ensure_user_speaker_eq_override()
  in gts9wifi-settings to ignore commented lines and avoid duplicate EQ chains.
- gts9d/thermal_guard: add skin-temperature thermal guard reading board_sensors
  ap_therm/blkt_thm NTCs with 3 C hysteresis, progressively capping CPU clusters
  and disabling boost when chassis temperature rises while staying zero-wakeup
  when dark and cool.
- gts9d/power & systemd slices: lower Performance uclamp_min_rt_default from
  1024 to 128, switch GPU devfreq fallback timer to deferrable @ 50 ms (paired
  with kernel retire-driven GPU devfreq scaling), apply cgroup v2 cpu.uclamp
  buckets (system.slice/background.slice caps + session.slice floor), add
  session.slice CPUWeight=200 and background.slice CPUWeight=50, and sync
  tuned.conf profile summaries.
- gts9d-session & audio/display/input: add opt-in seamless 60/120 Hz Adaptive
  VRR (Mutter IdleMonitor -> ana38407 vrr_fps) and OLED ACL selector (0/8/15/
  20%), orientation-aware quad CS35L45 speaker channel remapping on screen
  rotation, opt-in PipeWire WebRTC mic AEC/noise-suppression source, automatic
  FTS1BA90A touchscreen charger EMI filter sync on USB power uevents, S Pen
  tilt-parallax tuning, and opt-in rear camera low-light auto-flash toggle in
  gts9wifi-settings.
- udev: add 90-gts9wifi-ufs-tuning.rules to enable UFS WriteBooster (wb_on=1)
  on 1d84000.ufshc and set internal UFS LUNs to mq-deadline with 256 KiB
  read-ahead.
- gts9wifi-camera-calib & gts9wifi-settings: preserve existing non-CCM AWB/LSC/
  Agc tuning on re-run, extract OEM Planckian refPoints and 2D 17x13 LSC meshes
  from vendor Chromatix blobs, and sync default AWB presets with libcamera
  gts9wifi18.

* Sun Dec 27 2026 Lymeeee <mr_xunyu@163.com> - 0.18.20-1
- gts9wifi-librepods & gts9wifi-settings: redirect LibrePods installer/updater
  to Lymeeee/librepods_next latest GitHub Release (aarch64 RPM), supporting
  automatic install/upgrade, SHA256 verification (SHA256SUMS.txt or API digest),
  BlueZ DeviceID check, and user daemon/GNOME extension activation.

* Sun Dec 27 2026 Lymeeee <mr_xunyu@163.com> - 0.18.19-1
- gts9wifi-settings: sync front/rear camera AWB default presets with
  libcamera gts9wifi17 (front 1.08/0.88/2.2, rear 1.18/0.80/2.2).

* Sat Dec 26 2026 Lymeeee <mr_xunyu@163.com> - 0.18.18-1
- gts9d: add event-driven Wi-Fi regulatory domain guard (persists ISO alpha-2
  code in /var/lib/gts9wifi/wifi-regdom, applies at boot/ieee80211 uevent and
  re-applies after logind PrepareForSleep resume with zero polling).
- gts9d/D-Bus/CLI: expose GetWifiRegdom/SetWifiRegdom and `wifi-regdom`
  get/set in gts9wifi-device-control.
- gts9wifi-settings: add Wi-Fi 区域码 ComboRow + custom alpha-2 EntryRow on
  the Advanced page with live phy#0 country display.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.17-1
- gts9wifi-adsp-boot.service.d: add 30-gts9wifi-fastrpc-owner.conf to wait
  until udev assigns /dev/fastrpc-adsp to user `fastrpc`, preventing the boot
  EACCES race that left hexagonrpcd-adsp-sensorspd and iio-sensor-proxy down.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.16-1
- gts9wifi-settings: add S Pen palm-rejection controls (`touch_suppression`
  and `proximity_timeout_ms`, persisted across boots via `gts9d device-control`)
  and front/rear camera AWB red/blue gain bias tuning (`rGainScale`,
  `bGainScale`, `maxBlueGain`) backed by `gts9wifi-hardware-toggle`.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.15-1
- gts9wifi-cdsp-firmware.service: stop auto-starting `cdsp` at boot; keep it
  on-demand (`offline`) while still staging stock CDSP firmware and loading
  `system_heap`. Stock Samsung SM8550 CDSP firmware hits `sleep_statsi.c:532`
  every ~10 s when left idle without an active QNN sleep-disable vote keeper.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.14-1
- Disable and remove legacy unowned `gts9wifi-mem-reclaim.service` /
  `/usr/libexec/gts9wifi-mem-reclaim` on upgrade so it cannot strip CDSP NPU
  reserved-memory carveouts out of boot/vendor_boot DTBs.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.13-2
- Drop stray __pycache__ bytecode file from userspace tree.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.13-1
- Add Fedora/GNOME Adwaita offline charging mode (`gts9d charger`,
  `gts9wifi-charger.target`, `gts9wifi-lpcharge-generator`) with baked
  Adwaita Sans Bold typography, real-time wattage display, Fedora Blue
  target-reached state, and Plymouth-aligned Fedora lockup to intercept
  charger-triggered cold boots (`*.lpcharge=1` / `androidboot.mode=charger`)
  without launching the desktop stack.
- Retire `gts9wifi-cover-boot-guard`, superseded by offline charging mode.
- gts9wifi-cdsp-firmware.service: load `system_heap` and start the `cdsp`
  remoteproc after `gts9wifi-adsp-boot.service` (now that DTS opts out of
  early auto-boot), and grant `video` + `uaccess` permissions to
  `/dev/fastrpc-cdsp` and `/dev/dma_heap/system`.
- gts9wifi-ime / gts9wifi-settings: switch Wanxiang Pinyin install to the full
  edition including the `wanxiang-lts-zh-hans.gram` grammar model.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.12-1
- Add gts9wifi-cdsp-firmware.service to stage stock CDSP (NPU) firmware
  from /vendor/firmware_mnt/image/ into /lib/firmware/qcom/sm8550/.
- Add 72-gts9wifi-npu-flash-perms.rules for /dev/fastrpc-cdsp,
  /dev/dma_heap/system, and rear flash LED sysfs permissions.
- gts9wifi-settings: add master kill switches for rear flashlight (with
  live brightness slider) and vibration motor via gts9wifi-hardware-toggle.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.11-1
- gts9wifi-update: switch DEFAULT_TAG from legacy f45-testing to latest
  to match kernel.yml main branch releases.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.10-1
- fingerprintOverlay: read exact SDR luminance from kernel current_nits
  sysfs and shorten HBM exit fade to match DD=0 single-frame panel handoff.
- gts9wifi-update: add --if-newer mode (skip when up-to-date or low battery)
  and read sm5714-battery capacity directly in battery_ok().
- Add /usr/local/bin/dnf wrapper so `sudo dnf upgrade --refresh` automatically
  checks and flashes newer gts9wifi kernel bundles after DNF exits.
- gts9wifi-settings: remove manual kernel tag/flash controls, keeping rollback.

* Fri Dec 25 2026 Lymeeee <mr_xunyu@163.com> - 0.18.9-1
- gts9d: send value and trailing newline in a single write() syscall in
  SysRoot::write_line so sysfs store callbacks do not fail with -EINVAL.
- gts9wifi-speaker-protection: coalesce rapid resume requests via a
  flock-guarded pending flag instead of colliding on systemd-run.

* Wed Dec 23 2026 Lymeeee <mr_xunyu@163.com> - 0.18.8-1
- Narrow gts9wifi-protect kernel excludes so kernel-headers,
  kernel-srpm-macros, kernel-tools, and kernel-tools-libs can update.

* Wed Dec 23 2026 Lymeeee <mr_xunyu@163.com> - 0.18.7-1
- Move the package protection switch to the Advanced tab in
  gts9wifi-settings and update its description to match the DNF repo.

* Wed Dec 23 2026 Lymeeee <mr_xunyu@163.com> - 0.18.6-1
- Remove the obsolete "Update all components" group from gts9wifi-settings
  now that userspace packages are updated directly via DNF.

* Wed Dec 23 2026 Lymeeee <mr_xunyu@163.com> - 0.18.5-1
- Strip userspace RPM update and versionlock logic from gts9wifi-update;
  keep only check, kernel, rollback, calib, and wifi helpers.
- Point gts9wifi-settings "Update all" button to pkexec dnf upgrade.

* Wed Dec 23 2026 Lymeeee <mr_xunyu@163.com> - 0.18.4-1
- Ship /etc/yum.repos.d/gts9wifi.repo (priority=10) so DNF5 prefers the
  self-hosted GitHub Pages repository over Fedora official repos.
- Drop gts9wifi-*, libfprint, and qcom-va-driver from gts9wifi-protect
  excludes and remove legacy versionlock.d/*.list files on upgrade.

* Wed Dec 23 2026 Lymeeee <mr_xunyu@163.com> - 0.18.3-1
- Rebase Fedora 45 / GNOME 51 userspace migration onto main (0.18.3): keep
  GNOME Shell 51 extension support, RPM 6.1 --nosignature in gts9wifi-update,
  and f45-testing release isolation.
- Add fontconfig 65-gts9wifi-cjk-fallback.conf to keep English on Adwaita Sans
  and fall back to Microsoft YaHei then Noto Sans CJK SC for Chinese.

* Tue Dec 22 2026 Lymeeee <mr_xunyu@163.com> - 0.18.3-1
- Fix zbus 5 MessageStream backpressure self-deadlock in gts9d-session by
  replacing ephemeral Proxy::new calls with direct call_method timeouts and
  subscribing via MessageStream::for_match_rule in dedicated drainer tasks.
- Register AddMatch rules properly for PrepareForSleep, ScreenSaver
  ActiveChanged, Mutter DisplayConfig PowerSaveMode, and BlueZ signals in
  gts9d-session and spen_remote; also drop ephemeral Proxy::new in dbus_api.
- Restore non-blocking power-key lock wait with press-again-to-cancel, avoid
  redundant charge_hold/fast_charge D-Bus/Polkit writes, guard inhibit calls
  while sleeping, and watch charge-limit changes via inotify.
- Update default fingerprint runtime tag to gts9wifi-fingerprint-0.1.8-1.

* Tue Dec 22 2026 Lymeeee <mr_xunyu@163.com> - 0.18.2-1
- Replace the settings icon's metallic gradient bottom lip with a clean
  solid dark edge (#241f31).

* Tue Dec 22 2026 Lymeeee <mr_xunyu@163.com> - 0.18.1-1
- Replace gts9wifi-settings app icon with a GNOME HIG Adwaita-style flat
  tablet icon featuring matched-width switch/slider controls and a refined
  diagonal S Pen.

* Tue Dec 22 2026 Lymeeee <mr_xunyu@163.com> - 0.18.0-1
- Unify userspace daemons, timers, power/device controls, RTC anchor, cover
  boot guard, suspend/resume charge guards, and S Pen BLE remote into a
  single Rust multicall binary (gts9d daemon + gts9d session + compat
  symlinks).
- Export unified System D-Bus io.github.lymeeee.Gts9wifi with Polkit
  authorization; switch gts9wifi-settings to D-Bus with CLI/sysfs fallback.
- Remove python3-dbus runtime dependency and retired systemd timers/units.

* Tue Dec 22 2026 Lymeeee <mr_xunyu@163.com> - 0.17.171-1
- Change workstation battery protection tier from 60%/55% to 50%/45% (mapping
  legacy saved 60 to 50).

* Tue Dec 22 2026 Lymeeee <mr_xunyu@163.com> - 0.17.170-1
- Make fast charging (fast_charge=1) and screen-off direct charging
  (charge_hold) always enabled and remove both switches from Tab9 Settings,
  leaving only the 4-tier battery protection selector.
- Fix executable bit (100755) in git index for gts9wifi-suspend-charge-guard,
  gts9wifi-charge-resume, and tests/charge-mode.py.

* Tue Dec 22 2026 Lymeeee <mr_xunyu@163.com> - 0.17.169-1
- Battery protection tiers: upgrade charge-limit to a 4-option ComboRow
  (off/100% with always-on full bypass, 90%/85%, 80%/75%, 60%/55%) via
  charge_control_{end,start}_threshold, keeping backward compatibility with
  legacy 0/1 saved values.
- Remove the redundant charge-bypass and charge-full-bypass switches from the
  settings UI while keeping underlying kernel bypass and always-on 100%->95%
  gts9wifi-charge-guard behavior intact.
- Read charge_control_end_threshold dynamically in gts9wifi-charge-mode,
  gts9wifi-suspend-charge-guard, gts9wifi-charge-resume, and gts9wifi-power-key.
- udev: expose sm5714-battery charge_control_{start,end}_threshold (0664 video).

* Tue Dec 22 2026 Lymeeee <mr_xunyu@163.com> - 0.17.168-1
- gts9wifi-charge-mode: wait for SM5714 charging status to leave Charging
  before releasing sleep inhibitors at 90% (15 s cap), back off and dedupe
  OperationInProgress inhibitor errors, respect charge_bypass, watch
  charge-limit/charge-bypass files, and align do_suspend() with display_off.
- gts9wifi-power-key: defer to active sleep inhibitors before touching
  charge_hold/fast_charge and skip hold when charge_bypass=1 or cleared=nopps.
- gts9wifi-camera-suspend-pre: replace /proc fd shell fork loop with python3
  scandir scan to avoid ~19 s CPU stalls per suspend attempt.
- Add gts9wifi-charge-resume system-sleep hook and gts9wifi-suspend-charge-guard
  pre-suspend drop-in (05-) to fail lid-closed AC-wake suspends fast instead
  of looping past HoldoffTimeoutSec.

* Mon Dec 21 2026 Lymeeee <mr_xunyu@163.com> - 0.17.167-1
- spenOsd: replace 1 Hz present polling with GUdev power_supply uevent
  listener and match power_supply status case-insensitively.
- gts9wifi-spen-remote: remove unreachable return statement in tick().

* Mon Dec 21 2026 Lymeeee <mr_xunyu@163.com> - 0.17.166-1
- libwacom: declare Tilt and Distance axes on Samsung S Pen stylus and
  align tablet physical height to 148 mm.

* Mon Dec 21 2026 Lymeeee <mr_xunyu@163.com> - 0.17.165-1
- gts9wifi-charge-mode: block deep suspend while charging on AC whenever the
  90% charge limit (below 90%) or full-charge bypass (before full/bypass) is
  enabled, regardless of screen-off direct-charge or non-PPS fallback state.

* Mon Dec 21 2026 Lymeeee <mr_xunyu@163.com> - 0.17.164-1
- gts9wifi-device-control: update charge-limit label/description from 80%/75%
  to 90%/85% to match the updated sm5714 kernel default.

* Sun Dec 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.163-1
- gts9wifi-power: lower balanced X3 cap to 1977.6 MHz and relax schedutil
  rate_limit_us to 2/4/6 ms; keep GPU at 220-401 MHz @ 9 ms.

* Sun Dec 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.162-1
- gts9wifi-power: bump balanced GPU cap from 348 MHz to 401 MHz @ 9 ms.

* Sun Dec 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.161-1
- gts9wifi-power: finalize balanced at the SM8550 CPU sweet spot
  (1555.2 / 2054.4 / 2342.4 MHz, boost=0, rt_min_default=0, 1/2/4 ms
  schedutil) and GPU 220-348 MHz @ 9 ms (just over one 120 Hz frame).

* Sun Dec 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.160-1
- gts9wifi-power: tighten efficiency tuning in balanced and powersave:
  fix inverted powersave policy0 cap (1785.6 -> 1344 MHz) and drop GPU to
  <= 295 MHz @ 50 ms; in balanced, keep schedutil rate_limit_us at
  1000/2000/4000 us for daily responsiveness, cap policy7 (X3) at
  2092.8 MHz, and cap GPU at 295 MHz @ 10 ms.
- zram-generator: switch compression-algorithm from zstd to lzo-rle to
  lower CPU energy under multi-app swap while keeping better ratio than lz4.
- gts9wifi-settings: remove the ONLYOFFICE swap action and helper script
  (gts9wifi-office); rootfs already ships Fedora Workstation's LibreOffice.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.159-1
- 90-gts9wifi-usb-pm.rules: enable runtime PM (power/control=auto) on
  88e8000.phy (QMP combo PHY) now that kernel fixes guard DP Alt Mode and
  Type-C switch/mux MMIO.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.158-1
- gts9wifi-power: in balanced profile, cap policy0 (A510) at 1555.2 MHz
  to avoid high-voltage efficiency cliff above ~1.6 GHz, and lower GPU
  max frequency from 550 MHz to 475 MHz.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.157-1
- gts9wifi-charge-mode: drop the unconditional 2 s poll; stay idle on
  power_supply uevents and the switch file monitor, and poll only while AC is
  online with the switch on.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.156-1
- Replace "disable all logging" in Tab9 Settings with "volatile-only logging"
  (日志不落盘): keep journald in memory (Storage=volatile, RuntimeMaxUse=64M,
  no forwarding) instead of Storage=none, and stop wiping existing logs or
  clearing dmesg.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.155-1
- Move gts9wifi-bt-provision.service and gts9wifi-device-control.service from
  the rootfs overlay into gts9wifi-userspace so unit files and their
  /usr/libexec helpers are packaged and upgraded together.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.154-1
- gts9wifi-update no longer runs "dnf -y remove" on abrt/sos/libreport/satyr
  after a userspace upgrade. Removing a leftover libreport-filesystem pulled
  mdadm/udisks2/gvfs/gnome-shell/gdm and gts9wifi-userspace itself into the
  removal set and left the system half-uninstalled.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.153-1
- Ban cpu3-7 from irqbalance so device interrupts (notably ath11k Wi-Fi
  DP_EXT_IRQ, previously pinned to the X3) stay on the A510 cluster.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.152-1
- Exclude abrt/sos/libreport/satyr from rootfs builds and remove them if
  present during gts9wifi-update userspace upgrades.

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.151-1
- Enable Wi-Fi power_save in the balanced profile (use performance when
  low-latency streaming is needed).

* Fri Dec 18 2026 Lymeeee <mr_xunyu@163.com> - 0.17.150-1
- Lower RT uclamp_min_rt_default to 0 in powersave/balanced and switch cpuidle
  to teo when available in gts9wifi-power.
- Expose sm5714 fast_poll to group video and toggle it from gts9wifi-settings
  so idle discharging polls at 5 s instead of 1 s.
- Replace 0.5 s sleep polling in gts9wifi-hbm-guard with threading.Event.wait.
- Make gts9wifi-spen-remote event-driven via pen_docked POLLPRI, BlueZ D-Bus
  signals, and Gio.FileMonitor instead of a fixed 2 s timer.

* Thu Dec 17 2026 Lymeeee <mr_xunyu@163.com> - 0.17.149-1
- Confine system.slice to CPUs 0-4 (A510 + A715) and user background.slice
  to CPUs 0-2 (A510) via systemd slice drop-ins so background daemons and
  indexers stay off A710 (cpu5-6) and X3 (cpu7).

* Tue Dec 15 2026 Lymeeee <mr_xunyu@163.com> - 0.17.148-1
- Hold the FOD dim veil for 35 ms (2 TE frames) after fod_mode clears and ease
  it out over 180 ms in fingerprintOverlay.js so the desktop does not flash
  bright while the ANA38407 DDIC latches and ramps down from 900 nit HBM.

* Fri Dec 11 2026 Lymeeee <mr_xunyu@163.com> - 0.17.145-1
- Disable glibc 2.43+ AArch64 default 2 MiB THP malloc arenas via
  GLIBC_TUNABLES=glibc.malloc.hugetlb=0 (systemd system/user DefaultEnvironment,
  environment.d, and profile.d) and switch kernel THP policy to madvise via
  tmpfiles.d to prevent multi-threaded RSS bloat on 8 GiB tablets.

* Fri Dec 11 2026 Lymeeee <mr_xunyu@163.com> - 0.17.144-1
- Fix Gio.UnixFDList.get() usage in gts9wifi-charge-mode so logind sleep
  inhibitors are acquired without AttributeError.

* Thu Dec 10 2026 Lymeeee <mr_xunyu@163.com> - 0.17.143-1
- Prune older /var/lib/gts9wifi/boot-backup/* snapshots after a successful
  kernel + boot bundle flash so only the latest rollback snapshot is kept.
- Prune older cached kernel, boot bundle, and userspace/dynpart packages in
  /var/lib/gts9wifi/cache/<tag>/ after successful installs.

* Thu Dec 10 2026 Lymeeee <mr_xunyu@163.com> - 0.17.142-1
- Allow dir watch on gts9wifi_fingerprint_run_t in SELinux policy so GNOME
  Shell's Gio.FileMonitor on /run/gts9wifi-fingerprint works without AVC
  denials.
- Restore 2-frame paint settle in fingerprintOverlay.js before signalling UI
  readiness so the OLED FOD dim veil and white aperture are scanned out cleanly.

* Thu Dec 10 2026 Lymeeee <mr_xunyu@163.com> - 0.17.141-1
- Restore smooth 120 Hz desktop animations in balanced profile: lift
  uclamp_max back to 1024 (rt=512), raise mid/prime efficiency caps to
  2.05/2.34 GHz, tighten schedutil ramp to 1/2/4 ms and GPU polling to 10 ms.
- Raise powersave uclamp_max/rt to 384/256 (1.79/1.40/1.36 GHz) and
  performance rt_default to 1024.

* Thu Dec 10 2026 Lymeeee <mr_xunyu@163.com> - 0.17.140-1
- Re-tune gts9wifi-power and tuned profiles (powersave/balanced/performance)
  for SM8550-AC EAS efficiency: open A510 little-core frequency caps
  (1.79/2.02 GHz) with per-cluster schedutil rate limits, fix uclamp_min/max
  ordering so uclamp_max and uclamp_min_rt_default actually apply, and drop
  idle CPU/GPU floor clocks in performance mode.
- Hold power-saver profile via org.freedesktop.UPower.PowerProfiles while
  gts9wifi-charge-mode keeps the tablet awake for screen-off PPS charging.

* Wed Dec 09 2026 Lymeeee <mr_xunyu@163.com> - 0.17.139-1
- Tighten FOD dim veil entry/exit timing in fingerprintOverlay.js: watch
  /run/gts9wifi-fingerprint via Gio.FileMonitor instead of relying on 16/50 ms
  polling, wait 1 painted frame instead of 2 before signalling UI readiness,
  and poll HBM exit at 8 ms.
- Update default libfprint release tag in gts9wifi-update to
  libfprint-1.94.100-gts9wifi-5 (keeps session HBM alive across failed verify
  retries and polls UI readiness at 5 ms).

* Wed Dec 09 2026 Lymeeee <mr_xunyu@163.com> - 0.17.138-1
- Actually disable fingerprint authentication on GDM greeter by shipping an
  /etc/dconf/profile/gdm override that omits system-db:distro (whose
  authselect lock forced org.gnome.login-screen enable-fingerprint-authentication
  back to true) and locking the login-screen auth keys in gdm.d.  User sessions
  still use /etc/dconf/profile/user, keeping lock screen, Settings, sudo and
  polkit fingerprint working.

* Wed Dec 09 2026 Lymeeee <mr_xunyu@163.com> - 0.17.137-1
- Speed up boot and SSC sensor bring-up: run gts9wifi-wait-sensor-proxy.service
  asynchronously (Type=exec with RuntimeMaxSec=210, dropping the fixed 2 s
  ExecStartPre sleep), bundle gts9wifi-sensors-resume with faster polling
  (1 s ssccli timeout, 0.5 s retry interval, 90 attempts), and disable
  nfs-client.target and NetworkManager-wait-online.service so NetworkManager
  and gssproxy no longer block the GDM critical path.

* Wed Dec 09 2026 Lymeeee <mr_xunyu@163.com> - 0.17.136-1
- Fix FOD icon and dark badge staying invisible on 2nd/3rd verify retries when
  a new active lease arrives while the overlay container is still visible
  waiting for HBM exit.

* Wed Dec 09 2026 Lymeeee <mr_xunyu@163.com> - 0.17.135-1
- Switch FOD overlay to session-long HBM: apply SDR dim veil (0 in HDR) once
  when auth opens, keep a bright peak-luminance fingerprint icon until touch,
  and only swap icon to solid white circle on press with zero brightness jump.
- Disable fingerprint authentication on the GDM greeter only (via gdm dconf)
  so initial boot login unlocks login.keyring via password while lock screen,
  sudo and polkit keep fingerprint enabled.
- Point gts9wifi-update default libfprint tag to libfprint-1.94.100-gts9wifi-4.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.134-1
- Expose /sys/class/backlight/ae94000.dsi.0/hbm_nits as 0666 in
  72-gts9wifi-panel-hbm-perms.rules so GDM's dynamic gdm-greeter user can
  clear stale HDR HBM on fallback.
- Fix HDR FOD aperture dimming in fingerprintOverlay.js by passing explicit
  sRGB primaries (Clutter.Colorspace.to_primaries) to
  Clutter.ColorStateParams.new_full (primaries is non-nullable in GIR) and
  keeping the overlay raised above user-mode ModalDialog lightboxes.
- Cancel pending fingerprint verify/enroll and swallow the press + matching
  release/touch sequence whenever tapping outside the target circle, with
  deferred Cancel delivery if logind session lookup is still in flight.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.133-1
- Make the convertible power-key handler (gts9wifi-power-key.service +
  CHASSIS="convertible") always enabled in %post, drop the legacy
  /etc/gts9wifi/power-key-enabled gate and gts9wifi-powerkey-mode helper,
  and remove the "更好的电源键" switch from gts9wifi-settings.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.132-1
- Raise optical FOD HBM brightness to 900 nit (WRDISBV 2047) via
  72-gts9wifi-panel-hbm-perms.rules udev rule and render the white FOD
  aperture with an HDR-peak ClutterColorStateParams so Mutter's HDR SDR
  reference-white attenuation never dims the optical illumination circle.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.131-1
- Smooth the FOD HBM dim layer in fingerprintOverlay.js: split the dim
  backdrop into a dedicated GPU-animated St.Widget behind the white optical
  aperture, start fading in immediately on touch-down (with 16 ms active
  polling), wait for fod_mode=0 plus a 50 ms DDIC settle hold before fading
  out over 160 ms, and match SDR/HDR surround luminance accurately.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.130-1
- Label /dev/k250a (S3K250AF secure element used by EL721 libfprint) as
  gts9wifi_fingerprint_device_t in gts9wifi.fc and relabel it in %post,
  fixing SELinux enforcing AVC denials that broke fprintd device claim.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.129-1
- Switch `gts9wifi-update ffmpeg` from the retired patched ffmpeg-free
  GitHub release to standard full `ffmpeg` from RPM Fusion Free (enables
  rpmfusion-free-release if missing, swaps ffmpeg-free -> ffmpeg, and removes
  the legacy 50-ffmpeg.list versionlock), and update `check`/`check-all` to
  report `ffmpeg-libs` (full) vs `libavcodec-free` (free only).

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.128-1
- Remove 88e8000.phy (QMP combo PHY) from 90-gts9wifi-usb-pm.rules so it
  keeps upstream's pm_runtime_forbid() default, preventing post-resume
  USB-C DP Alt Mode / dock insertion hard lockups while retaining
  a600000.usb runtime PM.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.127-1
- Provision the native WCN6855 Wi-Fi MAC from Samsung EFS (wifi/.mac.info,
  fallback wifi/.mac.cob) into /soc@0/pcie@1c00000/pcie@0/wifi@0
  local-mac-address (big-endian) in gts9wifi-bt-provision, cached in
  /var/lib/gts9wifi/wifi-address, stopping ath11k from falling back to a
  per-boot randomized 00:03:7f:12:xx:yy permaddr.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.126-1
- Add patched mutter (built-in OLED EDR/HDR) component to gts9wifi-update
  (check-all, mutter, all, with versionlock 65-mutter.list) and display its
  status/description in gts9wifi-settings.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.125-1
- Switch fingerprintOverlay.js idle glyph from hand-drawn arcs to GNOME's
  native Adwaita auth-fingerprint-symbolic St.Icon.
- Add gts9wifi-hbm-guard daemon + systemd service to enforce OLED HBM thermal
  derating/cutoff (38-42 C) and low-battery lockout (<15% discharging) via
  hbm_max_nits, plus 72-gts9wifi-panel-hbm-perms.rules granting group video
  write access to hbm_nits.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.124-1
- Redesign fingerprintOverlay.js in One UI style: idle translucent dark badge
  with centered fingerprint glyph; on press, apply a gamma-corrected dynamic
  black dim layer (capping background luminance <= 140 nit during HBM) plus a
  soft cool halo around the undimmed pure-white optical sensor aperture.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.123-1
- Remove 90-gts9wifi-spen-no-wakeup.rules: the wacom-wez01 kernel driver
  already disables wakeup on its pen power_supply child and masks the S Pen
  dock IRQ during suspend, while keeping 10-0056's data IRQ armed for Book
  Cover Keyboard lid-open wake. Disabling 10-0056 power/wakeup in 0.17.122
  broke lid-open resume. Re-enable 10-0056 power/wakeup in %post on upgrade.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.122-1
- Fix 90-gts9wifi-spen-no-wakeup.rules to disable power/wakeup on the actual
  Wacom WEZ01 I2C device (10-0056) instead of its power_supply child
  gts9wifi-spen (which has no power/wakeup), preventing S Pen removal from
  waking the tablet and eliminating the udev error at boot.
- Add iio-sensor-proxy.service.d/10-gts9wifi-ordering.conf to order after
  hexagonrpcd-adsp-sensorspd.service and accept SIGKILL as clean exit.

* Tue Dec 08 2026 Lymeeee <mr_xunyu@163.com> - 0.17.121-1
- Add gts9wifi-adsp-boot.service.d/10-gts9wifi-no-delay.conf to drop the
  25s ExecStartPre sleep so ADSP boots immediately after panel cold-boot
  recovery (~6.8s) instead of late during GDM idle (~32s), fixing battery
  GDM idle hard resets.
- Allow GDM's dynamic greeter user to write SM5440 charge_hold* and SM5714
  fast_charge in 72-gts9wifi-charger-perms.rules so gts9wifi-charge-mode
  does not spam Permission denied on the login screen.
- Use GLibUnix.signal_add (with GLib.unix_signal_add fallback) in
  gts9wifi-charge-mode to silence PyGIDeprecationWarning.

* Thu Dec 03 2026 Lymeeee <mr_xunyu@163.com> - 0.17.120-1
- Update default PipeWire speaker EQ (90-gts9wifi-speaker-eq.conf) to match
  tuned user profile (Bass Enhancer level_out=0.43, drive=6.0, blend=-2.0,
  freq=180 Hz, floor=48 Hz; 125 Hz +8 dB bass peak and smoother treble roll-off).

* Thu Dec 03 2026 Lymeeee <mr_xunyu@163.com> - 0.17.119-1
- Tighten gts9wifi-cover-boot-guard wake trigger on cover-shut charger boots
  (lpcharge=1): only unblank on pogo cover open, SW_LID=0, or explicit
  KEY_POWER press instead of any stray EV_KEY/EV_ABS input event.

* Thu Dec 03 2026 Lymeeee <mr_xunyu@163.com> - 0.17.118-1
- Fix PPS direct charging when plugging in a charger during deep suspend:
  acquire a systemd-logind sleep:handle-lid-switch inhibitor and arm
  charge_hold synchronously on PrepareForSleep(False) for USB-PD/AC wakes so
  a closed folio lid cannot immediately re-suspend the tablet before PPS
  negotiation finishes, and handle kernel nopps hold clearing cleanly.

* Tue Dec 01 2026 Lymeeee <mr_xunyu@163.com> - 0.17.117-1
- Retune built-in PipeWire speaker EQ (90-gts9wifi-speaker-eq.conf):
  replace 4x 48 Hz Q=0.5 HPF with 48 Hz LR4 (2x Q=0.7071, 24 dB/oct),
  tighten Calf Bass Enhancer (level_out=0.501187, drive=6.5, blend=3.0,
  freq=170 Hz, floor=50 Hz), tighten 145 Hz bass peak, and deepen mid cuts.

* Sun Nov 29 2026 Lymeeee <mr_xunyu@163.com> - 0.17.116-1
- Add one-click Widevine DRM installer (gts9wifi-widevine) to Tab9 Settings:
  extracts the native Linux aarch64 libwidevinecdm.so from Google Chrome's
  official aarch64 RPM, installs it under /var/lib/widevine for Firefox and
  Chromium, updates the active user session MOZ_GMP_PATH, and labels it lib_t
  in gts9wifi.fc for SELinux enforcing compatibility.

* Sun Nov 29 2026 Lymeeee <mr_xunyu@163.com> - 0.17.115-1
- Fix silent PRIMARY_MI2S_RX playback in Samsung-Galaxy-Tab-S9-tplg.bin:
  use SD_LINE_IDX_I2S_SD1 (GPIO128 / i2s0_data1 = tdm0_dout) instead of
  SD_LINE_IDX_I2S_SD0 (GPIO127 / i2s0_data0 = tdm0_din).

* Sun Nov 29 2026 Lymeeee <mr_xunyu@163.com> - 0.17.114-1
- Switch Samsung-Galaxy-Tab-S9-tplg.bin back to pure 2-channel PRIMARY_MI2S_RX
  stereo (remove PRIMARY_TDM_RX_0 and narrow MultiMedia1/2/5 back to 2 ch),
  and drop the stale PRIMARY_TDM_RX_0 mixer reset from HiFi.conf.

* Fri Nov 27 2026 Lymeeee <mr_xunyu@163.com> - 0.17.113-1
- Speed up deep-suspend wake and prevent black-screen-on-wake stalls:
  - Explicitly call Mutter DisplayConfig PowerSaveMode=0 in gts9wifi-power-key
    when a wake power-key press arrives while the panel is dark, and on
    PrepareForSleep(false) when the lid is open.
  - Package gts9wifi-bt-sleep + gts9wifi-bt-resume into gts9wifi-userspace with
    non-blocking systemd-run post-resume Bluetooth recovery (and faster 0.2 s
    pre-suspend polling capped at 3 s) so user.slice thaws immediately.
  - Make gts9wifi-usb-host-resume post hook non-blocking via systemd-run.
* Fri Nov 27 2026 Lymeeee <mr_xunyu@163.com> - 0.17.112-1
- Fix GNOME Shell startup race in galaxy-tab-extension ScreenOffMenu and
  BrightnessOsdGuard: QuickSettings._setupIndicators() populates _system and
  _brightness asynchronously after awaiting network/bluetooth imports, so wait
  for quickSettings._indicators child-added (with a short retry fallback)
  instead of returning early when _system/_brightness is not yet ready.
- Rename the power menu item to "锁定屏幕" (Lock Screen), bind short power-key
  press in gts9wifi-power-key to lock + immediately blank the OLED panel
  (leaving lid-close immediate suspend unchanged), and automatically enter deep
  suspend after 5 minutes of locked-and-dark idle (deferring while 45W PPS
  charge-hold is active or a sleep inhibitor is held).
* Fri Nov 27 2026 Lymeeee <mr_xunyu@163.com> - 0.17.111-1
- Add a "关闭屏幕" (Turn Off Screen) action to the GNOME Shell Quick Settings
  power menu in galaxy-tab-extension: locks the screen via ScreenShield and
  blanks the OLED panel via Mutter DisplayConfig PowerSaveMode without
  entering system suspend.
* Fri Nov 27 2026 Lymeeee <mr_xunyu@163.com> - 0.17.110-1
- Raise zram0 size from 1843 MiB (1.8 GiB) to 3686 MiB (3.6 GiB, 50% of RAM)
  to prevent premature swap saturation while keeping zstd physical footprint
  bounded (~0.6-1.0 GiB typical).
* Fri Nov 27 2026 Lymeeee <mr_xunyu@163.com> - 0.17.109-1
- Subscribe gts9wifi-spen-remote to logind PrepareForSleep so it pauses connects
  during suspend, resets repair lockouts on resume, wakes a docked S Pen via
  pen_ble_wake before falling back to bond repair, and fixes the reconnect
  cooldown check.
- Fix gts9wifi-charge-mode blocked-suspend detection using CLOCK_BOOTTIME minus
  CLOCK_MONOTONIC instead of a 3 s wall-clock heuristic, guard duplicate
  engage() calls, and avoid re-arming charge_hold while already engaged.
* Fri Nov 27 2026 Lymeeee <mr_xunyu@163.com> - 0.17.108-1
- Cap zram0 at 1.8 GiB (1843 MiB) to avoid in-RAM compression thrash on 7.2 GiB RAM.
- Revert 99-gts9wifi-zram.conf back to vm.swappiness=180 and
  vm.watermark_scale_factor=125 (watermark_scale_factor=800 reserved ~1.2 GiB
  high watermark and would saturate a 1.8 GiB zram prematurely).
* Fri Nov 27 2026 Lymeeee <mr_xunyu@163.com> - 0.17.107-1
- Serialize gts9wifi-camera-resume after gts9wifi-speaker-protection-resume so
  PipeWire/WirePlumber does not probe ALSA while CS35L45 DSP1 firmware is
  reloading after suspend.
- Ignore qcom-iris video codec nodes (/dev/video17..18) in
  gts9wifi-camera-suspend-pre so hardware video playback does not stop
  PipeWire on every suspend.
- Make zram reclaim more proactive (vm.swappiness=200,
  vm.watermark_scale_factor=800) so kswapd compresses cold pages around
  60-70% memory utilization.
* Fri Nov 27 2026 Lymeeee <mr_xunyu@163.com> - 0.17.106-1
- Revert UCM2 speaker routing and PipeWire speaker EQ back to stable 2-ch
  PRIMARY_MI2S_RX stereo (all 4 CS35L45 amps: L=ASP_RX1, R=ASP_RX2) after
  4-ch TDM triggered slot-0-only output and CS35L45 5-0033 AMP_SHORT_ERR.
- Keep speaker icon, 30% default volume, hidden direct sink, and WirePlumber
  volume guard intact.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.105-1
- Add WirePlumber 0.5 Lua guard script (gts9wifi-speaker-volume-guard.lua)
  that automatically sets the raw CS35L45 Direct sink to 100% (unmuted) when
  gts9wifi_speaker_eq is the default sink, and clamps/locks it to <= 20%
  volume if anything directly selects the raw sink as default output.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.104-1
- Set device.form-factor = "speaker" and device.icon-name = "audio-speakers"
  on the gts9wifi_speaker_eq virtual sink so GNOME displays the speaker icon
  instead of the generic sound-card icon.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.103-1
- Refine gts9wifi-power balanced cluster caps to SM8550 TSMC N4P per-cluster
  efficiency sweet spots: A510 1.34 GHz (1344 MHz), A715+A710 1.92 GHz
  (1920 MHz, under the ~2.05 GHz knee), and X3 1.98 GHz (1977.6 MHz, under
  the ~2.0 GHz voltage cliff), keeping uclamp_max=460 and 8 ms schedutil.
- Lower powersave A510 cap to 1.11 GHz (1113.6 MHz).
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.102-1
- Make gts9wifi-power balanced profile genuinely conservative (~3 W target) and
  distinct from performance: disable boost, cap clusters at high-efficiency
  sweet spots (1.56 / 1.65 / 1.59 GHz), raise schedutil rate_limit_us to 8 ms,
  lower sched_util_clamp_max to 460 so EAS avoids waking CPU7 (X3) and keeps
  tasks in low OPPs, and cap GPU at 550 MHz @ 15 ms.
- Tighten powersave profile (uclamp_max=320, ~1.25 GHz caps, GPU <= 401 MHz)
  and ensure performance resets scaling_max_freq and uclamp_max back to full.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.101-1
- Hide raw CS35L45 Direct sink (media.class = Audio/Sink/Internal) by default
  in WirePlumber to prevent accidentally switching to the 100% hardware sink,
  and flip the gts9wifi-settings toggle to an opt-in debug "show direct" switch.
- Set state.default-volume = 0.027 (30% cubic) on gts9wifi_speaker_eq so fresh
  installs or state resets never initialize the speaker sink at 100% volume.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.100-1
- Gate the system 90-gts9wifi-speaker-eq.conf filter-chain on
  `gts9wifi.speaker-eq.custom = !true` and make gts9wifi-settings automatically
  inject `gts9wifi.speaker-eq.custom = true` into user copies so PipeWire never
  loads duplicate speaker EQ sinks when editing or reloading tuning.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.99-1
- Move fingerprint and camera calibration actions into a dedicated "硬件校准"
  group on the 配置 tab in gts9wifi-settings, keeping 高级 focused on updates,
  kernel flashing/rollback, and logging.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.98-1
- Replace typed-word confirmation (FLASH/ROLLBACK) in gts9wifi-settings with
  direct red destructive confirmation buttons for kernel flash and rollback.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.97-1
- Rename default PipeWire tuned speaker sink from "平板内置扬声器" to "内置扬声器".
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.96-1
- Disable unused ALSA Compress-Offload virtual card (alsa_card.comprC*) in
  WirePlumber, shorten default tuned speaker sink name to "平板内置扬声器"
  and raw hardware sink name to "CS35L45 Direct", and add a toggle in
  gts9wifi-settings to hide/show "CS35L45 Direct" via Audio/Sink/Internal.
- Auto-import the Pogo keyboard V37 firmware (stm32_gts9family.bin) from
  /vendor/firmware/keyboard_stm/ on boot in gts9wifi-keyboard-fw so fresh
  installs require zero manual firmware copying.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.95-1
- Switch ALSA UCM2 (HiFi.conf / Samsung-Galaxy-Tab-S9.conf) to 4-channel
  PRIMARY_TDM_RX_0 (PlaybackChannels 4, ASP_RX1 per-slot routing) and upgrade
  PipeWire 90-gts9wifi-speaker-eq.conf filter-chain from 2.0 to 4.0
  ([FL FR RL RR]) so GNOME speaker test and 4-channel playback drive all four
  speakers independently.
- Add one-click LibrePods (AirPods companion) installer in gts9wifi-settings
  (/usr/libexec/gts9wifi-librepods) downloading the aarch64 RPM from GitHub
  Releases and configuring BlueZ Apple DeviceID.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.94-1
- Switch CPU scaling across all profiles to EAS-preserving schedutil (with
  fast 2 ms rate_limit_us and 3.36 GHz boost on demand in balanced, 2.95 GHz
  cap in powersave, and elevated floor clocks in performance) and real GPU
  devfreq min/max/polling tuning (10 ms for 120 Hz in balanced/performance,
  475 MHz cap in powersave).
- Keep Wi-Fi power_save off in both balanced and performance (and on only in
  powersave), setting NetworkManager wifi.powersave=1 (ignore) so it does not
  override profile selection on reconnect.
- Integrate with GNOME's native power-profile switcher via tuned-ppd
  (gts9wifi-{powersave,balanced,performance} profiles) and remove the
  redundant performance-mode dropdown from gts9wifi-settings.
* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.93-1
- Ship built-in PipeWire speaker tuning (Calf Bass Enhancer LV2 + 9-band
  biquad EQ in 90-gts9wifi-speaker-eq.conf) and q6apm ALSA headroom drop-in
  (90-gts9wifi-alsa-headroom.conf), auto-loaded for all installs without
  EasyEffects buffer-underrun crackling.
- Replace EasyEffects installer in gts9wifi-settings with built-in speaker
  tuning editor and PipeWire reload actions; require
  pipewire-module-filter-chain-lv2 and lv2-calf-plugins.

* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.92-1
- Revert DACPCM Source back to ASP_RX1/ASP_RX2 bypass: routing through DSP_TX1
  without full CSPL_ENABLE/DSP_RX initialization caused crackling on
  volume/seek/play-pause transients and eventually tripped DSP mute.

* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.91-1
- Enable CS35L45 hardware speaker protection (DACPCM Source = DSP_TX1) across
  UCM2 and gts9wifi-speaker-routing after live playback verification confirmed
  per-unit factory Rdc selection (AL_SET_STATUS=2), zero CSPL_ERRORNO, and live
  voice-coil temperature tracking.

* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.90-1
- Build and ship Samsung-Galaxy-Tab-S9-tplg.bin with both 4-channel discrete
  PRIMARY_TDM_RX_0 (MODULE_ID_TDM_SINK 0x0700100E) and backwards-compatible
  2-channel PRIMARY_MI2S_RX, plus 2..4ch MultiMedia1/2/5 stream subgraphs.

* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.89-1
- Make gts9wifi-speaker-protection.service Type=simple so it does not block
  boot, and wait up to 90s on boot (15s on resume) for CS35L45 DSP1 controls
  to appear instead of timing out after 10s before the sound card finishes
  probing.

* Thu Nov 26 2026 Lymeeee <mr_xunyu@163.com> - 0.17.88-1
- Rebuild userspace RPM cleanly after GitHub Actions outage (includes all
  0.17.87 CS35L45 calibration/resume hook, PipeWire 4.0 upmix, and irqbalance
  preset changes).

* Wed Nov 25 2026 Lymeeee <mr_xunyu@163.com> - 0.17.87-1
- Fix CS35L45 speaker-protection CAL_CHECKSUM formula (CAL_R + 1, matching
  Linux cs-amp-lib.c) and write order (CAL_AMBIENT -> CAL_R -> CAL_STATUS ->
  CAL_CHECKSUM), and add a non-blocking systemd-sleep post hook to reload
  DSP1 and re-apply volatile calibration after resume.
- Ship PipeWire 2.0->4.0 PSD upmix drop-in configs (no-op on 2-ch sinks,
  ready for 4-channel TDM).

* Wed Nov 25 2026 Lymeeee <mr_xunyu@163.com> - 0.17.86-1
- Streamline gts9wifi-settings from 8 tabs to 6: merge charging controls into
  the Power tab, move the logging switch into Advanced, remove COPR, redundant
  check-all/reinstall-userspace actions and manual keyboard firmware picker,
  and show qcom-va-driver instead of legacy ffmpeg in Status.
- Fix broken RPM Fusion installed check ('未安装' vs 'not installed'), move
  blocking pkexec calls off the GTK main thread, and clean up the battery
  polling timer on window destroy.
- Lower gts9wifi-update kernel flash battery threshold from 60% to 25% and drop
  legacy ffmpeg from `gts9wifi-update all`.
- Relax gts9wifi-charge-guard.timer polling from 20s to 60s and require
  irqbalance so SoC SPI IRQs are not pinned exclusively to CPU0.

* Wed Nov 25 2026 Lymeeee <mr_xunyu@163.com> - 0.17.85-1
- Force fresh release metadata in gts9wifi-update kernel before selecting
  assets so a stale cached release JSON never causes an older kernel to be
  re-flashed; fail cleanly when explicit refresh fails and use mv -f to avoid
  interactive overwrite prompts on root-owned cache files.

* Tue Nov 24 2026 Lymeeee <mr_xunyu@163.com> - 0.17.84-1
- Keep PPS direct charging alive across power key, lid close, and power menu
  suspend by arming charge_hold proactively below 90% and blanking via Mutter
  DisplayConfig PowerSaveMode instead of read-only DRM dpms sysfs.
- Fix gts9wifi-cover-boot-guard panel blanking on charger boot (lpcharge=1)
  by using backlight bl_power (FB_BLANK_POWERDOWN) instead of read-only dpms.

* Tue Nov 24 2026 Lymeeee <mr_xunyu@163.com> - 0.17.83-1
- Enable runtime PM on 88e8000.phy (USB3 QMP combo PHY) in
  90-gts9wifi-usb-pm.rules and trigger GCC/GPUCC sync_state() in
  gts9wifi-mem-sleep once the GPU driver is bound, allowing usb3_phy_gdsc
  and usb30_prim_gdsc to collapse to off-0 when idle.

* Mon Nov 23 2026 Lymeeee <mr_xunyu@163.com> - 0.17.82-1
- Blacklist qcrypto (1dfa000.crypto holds a permanent sleep-set DDR
  bandwidth vote) and enable runtime PM on a600000.usb (drops its 1 GB/s
  sleep-set DDR vote when idle) to unblock deep suspend CXSD/AOSD.

* Mon Nov 23 2026 Lymeeee <mr_xunyu@163.com> - 0.17.81-1
- gts9wifi-speaker-protection: cache per-unit CS35L45 factory calibration
  (rdc/vsc/isc/temp) from sec_efs/cirrus into /var/lib/gts9wifi/speaker-cal,
  align DSP_RX1..8 sensor routing with Samsung mixer_paths.xml, and apply
  per-amp CAL_R/CAL_AMBIENT/CAL_STATUS/CAL_CHECKSUM/VSC/ISC controls (keeping
  DACPCM Source on ASP_RX1/2 until live DSP validation).

* Mon Nov 23 2026 Lymeeee <mr_xunyu@163.com> - 0.17.80-1
- Tune 99-gts9wifi-zram.conf for zstd zram: vm.swappiness=180,
  vm.page-cluster=0, vm.watermark_boost_factor=0, and
  vm.watermark_scale_factor=125.

* Mon Nov 23 2026 Lymeeee <mr_xunyu@163.com> - 0.17.79-1
- gts9wifi-update: fix Flatpak VA-API override to use --filesystem=host-os:ro
  and LIBVA_DRIVERS_PATH=/run/host/usr/lib64/qcom-va-driver-flatpak (Flatpak
  reserves /usr), drop the unnecessary Firefox policy from vaapi (and clean
  up the legacy entry), fix install_firefox_policy 0644 permissions, and
  match the actual display_delay V4L2 control name.

* Mon Nov 23 2026 Lymeeee <mr_xunyu@163.com> - 0.17.78-1
- gts9wifi-protect: drop the patched ffmpeg-free packages from EXCLUDES
  and protect qcom-va-driver instead; gts9wifi-update vaapi removes the
  legacy 50-ffmpeg.list versionlock.

* Mon Nov 23 2026 Lymeeee <mr_xunyu@163.com> - 0.17.77-1
- gts9wifi-update: add the vaapi component (qcom-va-driver RPM from
  latest, Firefox hardware-decoding policy, and system Flatpak VA-API
  override) and track it in check/check-all/all.

* Sat Nov 21 2026 Lymeeee <mr_xunyu@163.com> - 0.17.76-1
- Camera calibration: stop rewriting hi1337-gts9u-front-uw.yaml.  The
  front-uw sensor only exists on the Tab S9 Ultra; gts9wifi has a single
  front HI1337 and the YAML was never used.

* Sat Nov 21 2026 Lymeeee <mr_xunyu@163.com> - 0.17.75-1
- SELinux: restorecon runs as setfiles_t, which also needs stat and relabel
  access to the fingerprint runtime directories and device nodes, so the
  %post relabel completes with the policy enforced.

* Sat Nov 21 2026 Lymeeee <mr_xunyu@163.com> - 0.17.74-1
- SELinux: let rpm_script_t stat and relabel the fingerprint runtime
  directories and device nodes, so the %post restorecon works with the
  policy enforced instead of logging getattr denials.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.73-1
- SELinux: after the first-boot relabel has completed and the policy module
  is loaded, switch a permissive config to enforcing one time.  Fresh images
  still boot permissive for the relabel, and the stamp file keeps a later
  manual switch back to permissive.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.72-1
- SELinux policy: close the remaining permissive-only holes found by an
  enforcing soak: udev labeling of /dev/esfp0 and /dev/tee0, tmpfs
  association for /run, fprintd RuntimeDirectory removal, TEE access for
  the secure-start owner, the vndbinder context manager, and stat access
  for user tools.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.71-1
- SELinux policy follow-up: let the GNOME session, the UI broker and
  systemd manage the fingerprint runtime directory, so the lease handshake
  keeps working with the policy enforced.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.70-1
- Ship a small SELinux policy that labels the fingerprint lease
  directories and the EL721/qcomtee devices, allows fprintd the sysfs and
  device access it needs, and lets the camera sleep hook run systemctl.
  Rootfs installs relabel themselves on first boot, and pd-mapper plus
  hexagonrpcd run in unconfined_service_t instead of init_t.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.69-1
- Fingerprint target: show just the 3px white ring, fill it while the finger
  is down, and drop the black card backing.  A near-miss inside the padded
  ring no longer cancels; a press outside it still does.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.68-1
- Fingerprint target: drop the prompt text and let the card wrap the ring
  only, with a white outline so it stays visible on dark lock-screen
  wallpapers.  Raise the target above the screen-shield lightbox and the GDM
  dialog, which otherwise dim it into the shade, and observe presses with a
  stage capture handler so a tap outside the card cancels verification even
  while the lock screen holds its modal grab.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.67-1
- Draw the fingerprint target as a local black rounded card holding the ring
  and prompt instead of a full-screen shade, remove the close button, thicken
  the ring, and cancel on a press outside the card.  Global panel HBM stays.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.66-1
- Stop passing the removed affectsInputRegion chrome option to
  addTopChrome() on GNOME 50, which rejected it and aborted the whole
  Galaxy Tab Extension enable() (corner mask, keyboard helpers and OSDs
  included).  Non-reactive actors stay input-transparent there.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.65-1
- Enable authselect's with-fingerprint feature when installing the
  fingerprint stack.  GNOME 50 hides the Settings fingerprint row and never
  probes the lock-screen reader while authselect pins
  org.gnome.login-screen enable-fingerprint-authentication to false, and
  gdm-fingerprint needs pam_fprintd in fingerprint-auth.
- Correct the previous guidance: Fedora touches fingerprint-auth and
  system-auth only, so GDM's password prompt (password-auth) is not
  duplicated.  Sudo and console logins now try the fingerprint first.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.64-1
- Rename the shell extension to Galaxy Tab Extension (uuid
  galaxy-tab-extension@tabs9linux).  Device controls and the performance
  profile are removed from its settings page; Tab9 Settings is now the only
  place for them.  All other settings and runtime helpers are unchanged.
- Move the EL721 fingerprint target into the extension and run it in the
  user session, on the lock screen and in the GDM greeter, with the rounded
  corner mask following the same session modes.  Add a GDM dconf drop-in so
  GDM loads the system extension.  The standalone GTK4 overlay and its xdg
  autostart entry are removed.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.63-1
- fingerprint-overlay: parse logind's ActiveSession (session-id,
  object-path) instead of treating the struct as a path.  Without
  XDG_SESSION_ID in the GNOME autostart environment the fallback raised
  TypeError, so the overlay never sent Pulse, the driver kept touch
  suppression enabled, and presses never lit the target.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.62-1
- Add the EL721 full-screen fingerprint target overlay: a black
  compensation frame with a thin sensor ring, solid white feedback while
  the driver waits for a presented frame, the enrollment/verification
  prompt, and a GTK4 close button.  The close button asks the root broker
  to cancel the current fprintd operation.  Autostart in the GNOME user
  session; the GDM greeter is explicitly excluded.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.61-1
- Provision the native Bluetooth address into freshly flashed boot images:
  gts9wifi-update kernel --flash now patches the new boot/vendor_boot DTBs
  after writing and verifying them, before the reboot, so the first boot
  after a kernel update has a usable controller.
- bt-provision: write partitions through unbuffered pread/pwrite and verify
  the readback.  Buffered writes mixed with a raw SEEK_END lseek reported
  success but never reached the boot partition, so every boot rewrote it.
- Cache the Samsung EFS address in /var/lib/gts9wifi/bt-address and fall
  back to it when the EFS mount fails.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.60-1
- Remove the USB ECM/RNDIS debug network: the initramfs RNDIS hook, the
  ECM gadget service, the usb0 NetworkManager profile, the enable/disable
  switches in the settings app and the GNOME extension, and the gadget
  function/configfs options in the kernel config.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.59-1
- Keep the panel dark when a charger-triggered cold boot (lpcharge=1)
  starts with the folio cover already shut.  The firmware does not report
  SW_LID at boot, but the pogo controller's connected GPIO is 0 while the
  cover is closed; hold DPMS off until the cover connects or the user
  touches the tablet.

* Fri Nov 20 2026 Lymeeee <mr_xunyu@163.com> - 0.17.58-1
- Apply the charger sysfs permissions on driver bind as well: the i2c
  device exists before the driver probes, so the add event ran before
  charge_hold/fast_charge existed and the session could not engage the
  off-screen charge hold.

* Tue Nov 17 2026 Lymeeee <mr_xunyu@163.com> - 0.17.57-1
- Add the 息屏直充 charge mode: keep PPS direct charging alive with the
  panel off and enter deep sleep at 90%, backed by the new SM5440
  charge_hold sysfs attribute.

* Mon Nov 16 2026 Lymeeee <mr_xunyu@163.com> - 0.17.56-1
- Drop the SM5714 USB-PD unbind sleep hook.  The kernel keeps the PD
  stack alive across deep suspend and defers the charger-detach
  interrupt after resume; the userspace workaround is no longer wanted.

* Mon Nov 16 2026 Lymeeee <mr_xunyu@163.com> - 0.17.55-1
- Unbind the SM5714 USB-PD controller for the deep-suspend window when a
  charger is attached, and bind it again after resume.  The TCPM stack
  cannot handle a charger detach while suspended: the next resume (RTC or
  power key) stalls in the detach path and the PMIC hard-resets the SoC.
  The PD contract is renegotiated after resume; during sleep the source
  falls back to its default contract and charging continues.

* Mon Nov 16 2026 Lymeeee <mr_xunyu@163.com> - 0.17.54-1
- Require dtc at runtime: gts9wifi-bt-provision needs fdtget/fdtput to
  write local-bd-address into the boot DTBs.  Removing dtc during a
  build-tool cleanup left hci0 unconfigured on every boot and made
  Bluetooth unusable.

* Mon Nov 16 2026 Lymeeee <mr_xunyu@163.com> - 0.17.53-1
- Hide the internal CAMSS VFE video nodes from GStreamer's v4l2 device
  provider.  The camera app listed them as extra "rear" cameras next to
  the two libcamera cameras.  libcamera opens the media graph directly
  and is unaffected.

* Mon Nov 16 2026 Lymeeee <mr_xunyu@163.com> - 0.17.52-1
- Camera calibration: target the kernel's per-variant sensor model names
  (hi1337-gts9u-rear/front/front-uw) instead of the CCI instance names.
  The kernel now reports a distinct model per module.

* Sun Nov 15 2026 Lymeeee <mr_xunyu@163.com> - 0.17.51-1
- Settings: add "导入相机校准" under 高级 -> 相机.  It decodes the OEM
  Samsung Chromatix colour matrices from this unit's vendor partition and
  rewrites the libcamera HI1337 tuning file.  No kernel or libcamera
  rebuild is needed on the device.

* Sun Nov 15 2026 Lymeeee <mr_xunyu@163.com> - 0.17.50-1
- Fix the executable bit on gts9wifi-camera-suspend-pre.  It was installed
  0644, so systemd-suspend.service failed at ExecStartPre with 203/EXEC
  and every suspend attempt aborted before reaching sleep.
- CI now rejects non-executable helpers under /usr/bin, /usr/libexec and
  /usr/lib/systemd/system-sleep.

* Sun Nov 15 2026 Lymeeee <mr_xunyu@163.com> - 0.17.49-1
- Settings: add a Display page with switches for the automatic-brightness
  floor and the low-brightness warning.  The floor raises gsd-power's
  ambient target by the current manual offset, so the 36% floor holds at
  any slider position; manual brightness changes can still go below it.
  The warning's "set to 36%" action now also accounts for the auto target.
- libwacom: name the tablet "Samsung Galaxy Tab S9" and ship a Samsung S Pen
  stylus description with its single side button, replacing the generic
  two-button entry shown by the Wacom settings page.

* Sun Nov 15 2026 Lymeeee <mr_xunyu@163.com> - 0.17.48-1
- Run the camera-stop half of the suspend safety net from a
  systemd-suspend.service ExecStartPre drop-in.  systemd-sleep freezes
  user.slice before the system-sleep pre hooks, so the old pre hook blocked
  in `systemctl --user stop` for ~45 s and delayed every suspend.

* Fri Nov 13 2026 Lymeeee <mr_xunyu@163.com> - 0.17.47-1
- Raise the zram cap to 6 GiB and set vm.swappiness=100.  With the browser,
  WeChat, QQ and OnlyOFFICE open, the 4 GiB device already used 2.3 GiB of
  swap with only 1.5 GiB available, and the default 60 frees anonymous pages
  reluctantly.

* Fri Nov 13 2026 Lymeeee <mr_xunyu@163.com> - 0.17.46-1
- Verify downloaded release assets against the asset size/digest and resume
  interrupted transfers.  A truncated kernel RPM used to be accepted by
  curl and only failed at rpm install time, after the boot partitions had
  already been written.
- Unify the S Pen dock OSD wording as "S Pen 已离开/已吸附/充电中/已充满
  <battery>%".

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.45-1
- Fix the keyboard firmware helper's executable mode and stop ordering it
  before the display manager.
- Override the rootfs sensor-proxy unit so GDM does not wait for ADSP
  bring-up; the sensor proxy still runs after login.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.44-1
- Drop the ath11k deep-suspend unbind hook.  The kernel now keeps WoW for
  s2idle and uses the normal power-down path for deep suspend, which lets
  the PCIe/pwrseq stack cut the WCN6855 rails.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.43-1
- gts9wifi-settings: rename the desktop entry to 平板杂项设置.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.42-1
- gts9wifi-settings: the Simplified Chinese action now reinstalls packages
  whose zh_CN .mo files were never written by the rootfs build.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.41-1
- gts9wifi-update: add "calib" to import the fingerprint calibration on
  its own, without touching the installed packages.
- Settings: add the separate fingerprint-calibration button; "update all"
  still carries the installed fingerprint and ffmpeg packages.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.40-1
- gts9wifi-update: add check-all and all.  The update now covers
  userspace, dynpart, the patched libcamera (with LIBCAMERA-SHA256SUMS
  verification and a versionlock), fingerprint and ffmpeg; the kernel
  still requires an explicit --flash.  check-all can run unprivileged.
- Settings: replace the separate ffmpeg/fingerprint update rows with one
  "check all" dialog and one "update all" action.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.39-1
- Stop the user's PipeWire stack for the sleep window if a camera stream
  is still holding a video node, and restart it through a transient system
  unit after resume.  The VCM driver already has the runtime-only PM ops;
  this only releases the userspace owner so CAMSS and the lens cannot
  block deep suspend.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.38-1
- Remove the S Pen air-mouse pointer and gyro subscription.  The pen's
  BLE button now taps a configurable KEY_* shortcut (Settings > S Pen)
  and is ignored while the tip is in digitizer range, so the native
  stylus button keeps working without a double trigger.
- Add a "disable all logging" switch: stops journald storage,
  rsyslog/auditd/ABRT, clears /var/log, the journal, crash dumps and the
  kernel ring buffer, and a boot unit keeps it in effect.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.37-1
- Unbind ath11k_pci around deep suspend and probe it again on resume.
  The WoW policy keeps the WCN6855 powered, which drained roughly a
  quarter of the battery over one night and left the morning resume
  without Wi-Fi; the following suspend panicked.

* Thu Nov 12 2026 Lymeeee <mr_xunyu@163.com> - 0.17.36-1
- Switch /sys/power/mem_sleep to deep at boot now that RTC alarm wake
  from deep has been verified on the tablet.

* Wed Nov 11 2026 Lymeeee <mr_xunyu@163.com> - 0.17.35-1
- Add the S Pen air-mouse pointer: when the pen leaves the dock the
  spen-remote daemon switches the BLE sensor to pointer mode and feeds a
  uinput relative pointer; the Settings app gains an S Pen page with a
  toggle, plus revised Simplified Chinese strings.

* Wed Nov 11 2026 Lymeeee <mr_xunyu@163.com> - 0.17.34-1
- Install the fingerprint runtime 0.1.2 from the Settings button and pass
  --calib-from-device so this unit's sec_efs calibration is imported
  automatically

* Wed Nov 11 2026 Lymeeee <mr_xunyu@163.com> - 0.17.33-1
- Suppress the Shell brightness OSD only while the Quick Settings
  brightness slider is being dragged; the brightness keys, auto-brightness
  and other sources keep the normal OSD

* Wed Nov 11 2026 Lymeeee <mr_xunyu@163.com> - 0.17.32-1
- Require libcap explicitly so the file-capability repair has setcap
- Syntax-check gts9wifi-update in CI

* Wed Nov 11 2026 Lymeeee <mr_xunyu@163.com> - 0.17.31-1
- Import the fingerprint calibration from this unit's sec_efs with
  `--calib-from-device`; keep the supplied-directory path as `--calib`
- Stop recommending authselect's with-fingerprint feature: Fedora's GDM
  already uses the dedicated gdm-fingerprint PAM service, and the feature
  adds a second fingerprint prompt to the password stack

* Wed Nov 11 2026 Lymeeee <mr_xunyu@163.com> - 0.17.30-1
- Re-apply file capabilities from RPM's own metadata after install, repairing
  newuidmap/newgidmap, arping and the sssd helpers that older xattr-less
  rootfs tarballs stripped

* Tue Nov 10 2026 Lymeeee <mr_xunyu@163.com> - 0.17.29-1
- Shorten logind's post-resume lid holdoff to 5 s so closing the cover right
  after waking suspends the tablet instead of being ignored
- Enable the firmware CPU boost OPPs (CPU7 3.36 GHz) in balanced, sticky and
  performance, and keep them off in powersave

* Tue Nov 10 2026 Lymeeee <mr_xunyu@163.com> - 0.17.28-1
- Skip the low-brightness warning while gsd-power's idle dimming is active
  (Main.brightnessManager.dimming), so the automatic dim no longer pops it

* Tue Nov 10 2026 Lymeeee <mr_xunyu@163.com> - 0.17.27-1
- Add an ONLYOFFICE action that removes LibreOffice (RPM or Flatpak) when
  present and installs the official aarch64 RPM
- Rework the Rime action into the Wanxiang setup: remove ibus-libpinyin and
  libpinyin-data, install ibus-rime with the Wanxiang base dictionary, drop
  the grammar model, turn off inline preedit and make Rime the default source
- Send the low-brightness warning as a normal transient notification so it
  expires instead of staying until dismissed, and make clicking it set the
  brightness to 36%

* Tue Nov 10 2026 Lymeeee <mr_xunyu@163.com> - 0.17.26-1
- Show all Shell OSDs at the top edge by mirroring the theme's bottom margin
  instead of anchoring them at the bottom
- Feed the OSD level bar a 0-1 fraction so a full S Pen battery is white, not
  the red overdrive colour Shell 50 uses past its 1.0 threshold
- Never report a missing /run/gts9wifi/spen-battery file as 0% battery
- Fill the missing Settings > System > About processor row on arm64 with a
  libgtop shim that reports the device CPU model

* Mon Nov 09 2026 Lymeeee <mr_xunyu@163.com> - 0.17.25-1
- Translate the Tab9 Settings UI, device control labels, desktop entry and
  the GNOME extension preferences to Simplified Chinese

* Mon Nov 09 2026 Lymeeee <mr_xunyu@163.com> - 0.17.24-1
- Fix the Shell 50 OSD level bar: pass null instead of -1 so only the
  S Pen battery popup shows a bar, and clamp it to 0-100
- Drop the meaningless Caps Lock level bar

* Sat Nov 07 2026 Lymeeee <mr_xunyu@163.com> - 0.17.1-1
- Temporarily lift gts9wifi-protect excludes and versionlocks while the
  updater installs userspace, FFmpeg, fingerprint or kernel packages, and
  restore both afterwards (including on failure or interrupt)

* Sat Nov 07 2026 Lymeeee <mr_xunyu@163.com> - 0.17.0-1
- Install the gts9wifi-dynpart aarch64 RPM alongside userspace updates,
  providing the Android super dynamic-partition mappings and vendor mounts

* Sat Nov 07 2026 Lymeeee <mr_xunyu@163.com> - 0.16.2-1
- Pre-render the Plymouth theme images at panel size so the boot splash
  is no longer aliased by Plymouth's fixed 2x2 Image.Scale

* Sat Nov 07 2026 Lymeeee <mr_xunyu@163.com> - 0.16.1-1
- Fix the kernel update's EXIT trap so a successful flash no longer ends
  with an unbound-variable error and a non-zero status

* Fri Nov 06 2026 Lymeeee <mr_xunyu@163.com> - 0.16.0-1
- Restore the system clock from the continuing PMIC RTC counter before
  the network is up, without writing Android's RTC

* Fri Nov 06 2026 Lymeeee <mr_xunyu@163.com> - 0.15.0-1
- Skip the panel recovery platform-suspend cycle when the driver already
  reported a valid ANA38407 panel ID, and retry the cycle if a wake event
  aborts it
- Remove the fixed two-second delay before the panel check
- Accept NUL padding after the appended DTB and provision vendor_boot before
  boot, so one copy cannot hide the other
- Shrink the Samsung wordmark on the boot splash
- Pair the docked S Pen over BLE and publish its battery through BlueZ

* Fri Nov 06 2026 Lymeeee <mr_xunyu@163.com> - 0.14.0-1
- Add a libwacom definition so GNOME treats the S Pen as a
  display-integrated digitizer and maps it to the panel in every rotation
- Pick the newest release asset by version instead of filename order and
  refresh release metadata older than five minutes

* Thu Nov 05 2026 Lymeeee <mr_xunyu@163.com> - 0.13.0-1
- Anti-alias the Plymouth spinner and add live battery telemetry
- Add automatic charging bypass at 100 % with a 95 % release
- Grant the desktop user video-group access for the device controls
- Retry the keyboard V37 update after the root filesystem is mounted
- Set the GNOME per-user language when switching to Chinese

* Thu Nov 05 2026 Lymeeee <mr_xunyu@163.com> - 0.12.0-1
- Fix the CS35L45 right-channel routing (Front/Rear Right to ASP_RX2)
- Reapply speaker gains and routing after alsa-restore

* Wed Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.11.0-1
- Port the convertible power-key user service with a settings toggle

* Wed Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.10.0-1
- Add the IBus Rime / 雾凇拼音 one-click installer

* Wed Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.9.0-1
- Add setup helpers: mirrors, RPM Fusion/Copr, Chinese locale, protection

* Wed Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.8.0-1
- Add the Tab9 Settings GTK4/libadwaita application

* Wed Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.7.0-1
- Ship the GTS9 Plymouth theme in the rootfs and select it on install

* Wed Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.6.0-1
- Add gts9wifi-update fingerprint: libfprint EL721 + runtime, mounts,
  services, versionlock and optional calibration import

* Wed Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.5.0-1
- Add power profile and USB debug network controls to the settings page
- Add the pkexec helper for privileged settings actions

* Wed Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.4.0-1
- Default fast charging on and add the one-time default service
- Disable the USB debug net by default, with a rescue flag file
- Add gts9wifi-power profiles and Wi-Fi powersave default

* Tue Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.3.0-1
- Add gts9wifi-update ffmpeg to install and lock the rebuilt ffmpeg-free RPMs
- Set Firefox media.hardware-video-decoding.force-enabled policy

* Tue Nov 04 2026 Lymeeee <mr_xunyu@163.com> - 0.2.0-1
- Add gts9wifi-update with kernel self-flash, rollback and versionlock
- Initial port of the Tab9 Extras v6 extension and device helpers
