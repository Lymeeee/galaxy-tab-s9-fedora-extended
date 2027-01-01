# 已知问题与修复记录

本文记录当前 SM-X710（`gts9wifi`，Fedora 45 / GNOME 51 / 内核 `7.4.0-gts9wifi`）上仍存在的限制，以及历史上已经解决的主要硬件/系统问题。

---

## 当前限制与已知问题

### 1. 屏下光学指纹（EgisTec EL721）
- 通过定制 `libfprint` 驱动 + `gts9wifi-fingerprint` 安全启动服务 + GNOME Shell 扩展遮罩已完成录入和验证，实测基本每次都能稳定解开（整体手感和过渡动画略逊于安卓原厂）。
- 首次启用指纹前需在「平板杂项设置」或终端执行 `sudo gts9wifi-update calib --calib-from-device`，从本机只读 `sec_efs` 分区导入本机独有的原厂校准文件 `calib.dat`（安装 Fedora 不会触碰 `sec_efs`）。

### 2. 暂不计划启用的硬件/功能
- **原生硬件 GPS（GNSS）**：高通将其集成在 `MPSS` 基带子系统内，开启需永久占用 300+ MiB 保留内存且易干扰深度休眠，暂不启用。
- **高通闭源硬件后端 ISP（Spectra `ICP`/`IPE`/`BPS`）**：无开源固件协议与主线驱动，当前由 `qcom-camss` + `libcamera`（原厂 CCM + 径向 LSC + 2D AF + 白平衡微调）替代。

### 3. 首次刷入引导包后需多重启一次
- 刷入新的内核引导包（boot bundle）后，首次启动时系统会自动从原厂 EFS 提取本机原生 **蓝牙 MAC** 和 **Wi-Fi MAC** 并写入 DTB，因此需要再重启一次才能生效。

### 4. `/vendor`（安卓 `super` 分区）默认不挂载
- 本系统不依赖挂载安卓的 `/vendor` 分区，所有必需固件均独立存放在 Linux 根文件系统的 `/lib/firmware` 中。

### 5. SELinux 首次启动自动 relabel
- 根文件系统在无 SELinux 环境下打包，首次开机时会自动以 permissive 模式完成全盘 relabel 并重启一次；此后所有正常启动均运行在 **enforcing** 模式。

### 6. 部分应用需要满血版 FFmpeg
- Fedora 官方源自带的 `ffmpeg-free` 移除了部分专利编解码器；可在 **平板杂项设置** 中启用 RPM Fusion，然后执行 `sudo dnf swap ffmpeg-free ffmpeg --allowerasing` 切换至完整版 `ffmpeg`（支持 H.264/HEVC/HDR10 硬解）。

---

## 已解决的主要问题（历史记录）

以下问题曾在上游或早期版本中长期存在，现均已彻底修复：

- **内核升级至 `7.3.6-gts9wifi`（解决旧版 7.2.1–7.2.6 Wi-Fi 回归）**：已不再锁死在 7.2.0，Wi-Fi 6E 与蓝牙均正常。
- **全生态 VA-API 硬件视频编解码**：通过 `qcom-va-driver` + `qcom-iris` HFI gen2 补丁，实现 H.264/HEVC 硬件编解码与 VP9/AV1 硬件解码；Firefox、GStreamer、FFmpeg、Flatpak Moonlight 均可直接调用硬解，不再需要魔改 FFmpeg。
- **内置 OLED 屏 HDR（EDR）**：通过内核 `ana38407` 安全 HBM 接口（`hbm_nits` / `hbm_max_nits` + 租约看门狗）、温控电池保护守护进程 `gts9wifi-hbm-guard` 以及定制 Mutter 50.6 补丁（CIE L* 感知亮度曲线 + 会话切换自动释放 HBM），实现了内置屏 HDR/EDR 显示。
- **四喇叭 4.0 TDM + CS35L45 硬件保护**：自动从 `sec_efs/cirrus/` 提取 13 份原厂扬声器校准文件并按 Cirrus 官方校验和规则写入 DSP（含休眠唤醒自动恢复），升级为 4 声道独立 TDM 拓扑 + PipeWire 2.0→4.0 升混与调音。
- **前后置摄像头与连续自动对焦（AF）**：修正前摄 I2C 地址并补全 `libcamera` HI1337 传感器 helper 与局部爬山 + 抛物线拟合自动对焦，后摄不再锁死在手动定焦 384。
- **Deep Suspend 深度休眠**：可稳定进入 `deep` 休眠，实测待机耗电略低于安卓；修复了休眠唤醒后插入 USB-C 扩展坞/DP Alt Mode 硬卡死问题（`88e8000.phy` runtime PM 与 `phy-qcom-qmp-combo.c` 修复）。
- **GDM 拔电静置硬重启**：移除 `gts9wifi-adsp-boot.service` 冗余延时，避免晚于 `deferred_probe_timeout` 裸启 ADSP 导致 SoC 锁死。
- **S Pen 完整体验**：支持防误触、悬停、4096 级压感、磁吸充电/拔出弹窗、蓝牙电量读取与蓝牙按键。
- **官方皮套键盘**：Pogo 键盘、触控板、合盖休眠与开盖唤醒均正常。
- **45W PPS 快充、满电自动旁路与离线关机充电**：电池电量校准（解除早期 96% 上限）、SM5440 PPS 直充（含冷启动自动 CC 重握）、满电自动旁路及基于 `gts9wifi-lpcharge-generator` + `gts9d charger` 的 Fedora/Adwaita 独立离线关机充电界面均已正常工作。
