# 硬件适配笔记（SM-X710 / gts9wifi）

本文简要记录 Galaxy Tab S9 Wi-Fi（SoC：高通 SM8550）在 Fedora 44 / GNOME 50 / 内核 `7.3.6-gts9wifi` 上各子系统的实际实现方案与关键细节，方便日后维护或排查。

---

## 显示与 HDR（EDR）

- **面板**：三星 11" AMOLED（2560×1600 @ 120 Hz，DSC 1.1 8-bpc），驱动为 `panel-samsung-ana38407.c`，背光节点位于 `/sys/class/backlight/ae94000.dsi.0/`（普通 SDR 模式上限约 420 nit）。
- **HDR / EDR 实现**：
  - 内核 `ana38407` 暴露 `hbm_nits`（租约看门狗 60 秒）与 root-only 的 `hbm_max_nits` 上限接口，并开启 DPU 8-bpc 硬件抖动。
  - `gts9wifi-hbm-guard` 守护进程根据温度与电量动态限制 `hbm_max_nits`，防止过热或低电烧屏。
  - 定制版 `mutter`（`repo/mutter/gts9wifi-mutter-edr.patch`）将内置 DSI OLED 识别为 sysfs-HBM EDR 面板：在 HDR 模式下将面板硬件固定在 900 nit HBM（每 20 秒续租），用 CIE L* 感知曲线通过着色器平滑调节 SDR 参考白亮度（10–420 nit）；切换 VT、切换用户或登出回到 GDM 时自动释放 HBM，恢复常规 sysfs 背光控制。
- **低亮度 PWM 保护**：GNOME 扩展提供自动亮度下限保护与低亮度提醒，避免跌出 DC 调光区间。

---

## 触控屏与 S Pen

- **触控 IC**：ST `fts1ba90a`，支持双击唤醒（通过 DTS/驱动配置），DTS 做了横屏坐标轴映射以对齐默认横屏方向。
- **S Pen（Wacom 电磁笔）**：
  - 支持悬停检测、4096 级压感、笔尖侧键与系统级防误触。
  - 用户态守护进程支持磁吸充电/拔出桌面弹窗提示、蓝牙连接电量读取以及 S Pen 蓝牙遥控按键。

---

## 音频（四喇叭 4.0 TDM + CS35L45 硬件保护）

- **硬件**：4 颗 Cirrus Logic CS35L45 功放（横屏前摄在上：FL=`0x31`、FR=`0x33`、RL=`0x30`、RR=`0x32`）。
- **原厂校准与保护**：`gts9wifi-speaker-protection` 首次启动时自动从 `sec_efs/cirrus/` 导出 13 份原厂校准数据并缓存至 `/var/lib/gts9wifi/speaker-cal/`，按 Cirrus 官方校验和（`CAL_CHECKSUM = CAL_R + 1`）写入 DSP；深度休眠唤醒时通过 `systemd/system-sleep` hook 自动重载易失校准寄存器。
- **4.0 声道输出**：使用定制 4-slot `PRIMARY_TDM_RX_0` AudioReach 拓扑 + `sc8280xp` 4 声道 TDM 配置 + ALSA UCM2 4 声道配置 + PipeWire `2.0 → 4.0` 升混与内置调音 EQ。

---

## GPU 与视频硬件编解码（VA-API）

- **GPU**：Adreno 740（主线 `msm` 驱动 + Mesa Freedreno），完整支持 OpenGL / Vulkan 硬件加速。
- **VPU（Qualcomm Iris / VPU 3.0）**：
  - 内核合入 5 枚 `qcom-iris` HFI gen2 补丁；用户态安装定制 `qcom-va-driver`（含 Flatpak 注入目录 `/run/host/usr/lib64/qcom-va-driver-flatpak`）。
  - 支持 H.264 / HEVC 硬件编解码及 VP9 / AV1 硬件解码；Firefox、GStreamer、FFmpeg（通过 `gts9wifi-update ffmpeg` 安装 RPM Fusion 完整版）与 Flatpak Moonlight 均可原生调用 VA-API。

---

## Wi-Fi 与蓝牙（WCN6855）

- **Wi-Fi**：`ath11k` 驱动，支持 Wi-Fi 6 / 6E（2.4 / 5 / 6 GHz）。系统首次启动会自动从原厂 EFS 提取本机原生 Wi-Fi MAC 并写入 DTB。
- **蓝牙**：`hci_qca` 驱动，同样从 EFS 自动提取原生蓝牙 MAC 写入 DTB（刷入新引导包后需多重启一次生效）。

---

## 电池与充电（SM5714 + SM5440）

- **基础充电与保护**：SM5714（I2C `6-0049`）提供 `fast_charge`、`charge_limit`（80% 停充 / 75% 恢复）、`charge_bypass`（旁路直供电），配合用户态实现充满后自动旁路（100% 停充 / 95% 恢复）。
- **45W PPS 直充**：SM5440（I2C `4-0063`）负责高压大电流 PPS 直充；配合 `gts9wifi-charge-mode` 支持息屏直充（充至 90% 后转入深度休眠）。

---

## 摄像头（前后摄 + 自动对焦）

- **硬件**：后置 13 MP HI1337 + DW9808 对焦马达；前置 12 MP HI1337。
- **软件栈**：`libcamera` 定制补丁补全了 HI1337 传感器 helper（自动曝光/自动白平衡），并为后摄实现了局部方向爬山 + 三点抛物线拟合的连续自动对焦（AF）。

---

## 传感器（ADSP / SSC）

- 通过 `hexagonrpcd` + `iio-sensor-proxy` 提供加速度计、陀螺仪、环境光传感器（自动旋转、自动亮度、平板/笔记本形态检测）。
- `gts9wifi-adsp-boot.service` 在面板冷启动恢复后立即拉起 `remoteproc0 (adsp)`，确保传感器与音频 DSP 稳定上线。

---

## USB-C（USB 3.2 10Gbps + DP Alt Mode）

- 支持 USB 3.2 Gen2 10Gbps 数据传输与 Type-C DisplayPort Alt Mode 外接显示器输出。
- 保留 `88e8000.phy` 默认 `power/control=on` 并在内核 `phy-qcom-qmp-combo.c` 中补齐 runtime PM 保护，确保深度休眠唤醒后插拔扩展坞与 DP 线稳定不卡死。

---

## 官方皮套键盘与霍尔开关

- Pogo 触点键盘固件位于 `/lib/firmware/keyboard_stm/stm32_gts9family.bin`，支持键盘输入、触控板手势。
- 磁吸霍尔开关（`SW_LID`）支持合盖熄屏休眠与开盖自动唤醒。

---

## 屏下光学指纹（EgisTec EL721）

- 依赖内核 `ana38407` 的 `fod_mode` / `fod_brightness`（900 nit HBM 补光）、安全元件 `/dev/k250a`（SELinux 类型 `gts9wifi_fingerprint_device_t`）、定制 `libfprint` 驱动及 `gts9wifi-fingerprint-ui-broker`。
- GNOME Shell 扩展在验证/录入时绘制屏下高亮光斑（在 HDR 模式下通过显式 `Clutter.ColorStateParams` 保持 900 nit 峰值）与背景压暗遮罩；点击目标圆外空白区域可直接取消当前验证或录入并吞掉本次点击。
