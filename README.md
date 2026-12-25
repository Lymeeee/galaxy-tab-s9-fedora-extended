> [!IMPORTANT]
> ### 开宗明义：完全可以日用。
> ### 严重警告：安装Linux需要解锁BL，需要一个可以用的Recovery，而且安装时会清空你平板上的的所有数据。运行安装脚本需要一台Linux系统的电脑，或者mac也行，实在不行安卓手机装个termux也不是不能跑

---


## 状态

我自己在用，所以说稳定性没必要担心，哪里不能用的话我比你还急

| 硬件/功能 | 状态 |
|---|---|
| CPU | 正常 |
| GPU | 正常（视频硬解全生态可用；可在杂项设置里开启 RPM Fusion 安装满血版 ffmpeg） |
| WLAN | 正常（Wi-Fi 6E，自动注入原厂 EFS MAC） |
| 蓝牙 | 正常（自动注入原厂 EFS MAC） |
| 休眠 | 正常（Deep Suspend，实测休眠耗电比安卓少一丢丢） |
| 扬声器 | 正常（4.0 独立 TDM + 原厂校准保护 + 内置调音 EQ） |
| 震动 | 正常（`gpio-vibrator`，杂项设置提供物理级总开关防误触发） |
| 相机和闪光灯 | 正常（前后摄 + 连续自动对焦 + 原厂 CCM + 杂项设置白平衡微调；后置闪光灯/手电筒支持多档亮度调节，杂项设置提供总开关与亮度滑块） |
| 充电 | 最高可以握手 45W PPS（支持 90%/80%/50% 电池保护、满电自动旁路直供电与独立离线关机充电界面） |
| 屏幕 | 正常（120Hz DSC + 900 nit HDR/EDR + 内核 DRM Atomic 同步 HBM 切换） |
| 官方皮套键盘 | 正常（合盖休眠开盖唤醒也正常） |
| USBC接口 | USB3.2 10G（DP Alt 视频 + DP 音频输出正常） |
| 传感器 | 正常（加速度计 / 陀螺仪 / 环境光） |
| 指纹 | 正常（光学指纹录入/验证可用，实测基本每次都能解开，略逊于原厂手感） |
| NPU | 已打通内核 CDSP / FastRPC（Hexagon HTP v73，按需启动零休眠开销，固件自动从原厂分区提取） |
| GPS | 未启用（高通将 GNSS 放在 MPSS 基带子系统内，开启会常驻吃掉 300+ MiB 内存且极易影响深度休眠） |
| SELinux | 正常（Enforcing） |
| S Pen | 正常（写写画画/防误触可调/悬停/4096压感/倾斜/充电与拔出弹窗/蓝牙电量/蓝牙按键） |

  离线关机充电：关机状态下插入充电器会直接进入独立 Fedora 离线充电界面（显示电量环、实时功率与电池保护上限变色，6 秒自动息屏防烧屏；合盖插电自动保持黑屏；短按电源键或开盖查看电量，长按电源键 ≥1.5 秒直接开机进桌面，拔电 3 秒自动关机）

---

## 镜像与更新

所有用户态 RPM 包（`gts9wifi-userspace`、`gts9wifi-dynpart`、`gts9wifi-fingerprint`、`libfprint`、`libcamera`、`qcom-va-driver`、`mutter`、`librepods`）均通过自建 GitHub Pages DNF 源分发（`/etc/yum.repos.d/gts9wifi.repo`，`priority=10`，只保留最新 1 版）；内核镜像与快照在 [Releases](https://github.com/Lymeeee/galaxy-tab-s9-fedora-extended/releases) 中发布：

- **`latest`** — 滚动内核频道，`gts9wifi-update` 默认从这里拉取当前最新的内核 RPM 与 TWRP 刷机包。
- **`kernel-7.4.0-<YYYYMMDD>.<run>`** — 不可变内核快照（包含内核 RPM、TWRP 刷机包 `gts9wifi-fedora-7.4.0-<build>.zip`、`BUILD-METADATA.txt` 和校验文件），可用于通过 `gts9wifi-update kernel --tag ...` 固定或回滚到指定内核版本。
- **`rootfs-…`** — 开箱即用的 Fedora 45 GNOME 根文件系统压缩包，内置 GNOME 桌面、设备用户态组件、固件和对应内核模块。

完整安装步骤见 [安装指南 (INSTALL.md)](INSTALL.md)。系统装好后的日常更新命令：

```sh
sudo dnf upgrade --refresh           # 一步到位：更新全部系统/设备用户态 RPM，并自动检查/刷写新版内核（电量不足或已是最新会自动跳过）
sudo gts9wifi-update check           # 查看本机内核/启动分区与远端版本状态
sudo gts9wifi-update rollback        # 恢复最近一次自动保留的 boot/init_boot/vendor_boot/dtbo 分区与内核备份
```

更多技术细节和说明文档见 `docs/`：
- [设备控制与电源选项](docs/Device-Controls.md)
- [硬件适配笔记](docs/Hardware-Notes.md)
- [已知问题与修复记录](docs/Known-Issues.md)

---

## 排障与调试：免 Recovery 读取 `/proc/last_kmsg`

默认日用为了省电和减少闪存写入会关闭持久化磁盘日志（`Storage=volatile`）；如果遇到**内核早期卡死（挂载根分区前黑屏）**，或者清掉 `dtbo` / `vendor_boot` 后无法进入 TWRP，传统 `journalctl` 和 Recovery 都拿不到现场。

内核对此做了一套**零额外功耗、无需 Recovery** 的持久内存日志机制（`0052-soc-qcom-sec-log-expose-proc-last-kmsg.patch`）：

- 利用三星 Bootloader 保留的 2 MiB 持久内存环形区 `sec_log_buf`（以 `MEMREMAP_WC` + `wmb()` 映射，确保强制按键重启前最后的 `printk` 也能落入 DRAM 而不滞留在 CPU 缓存）。
- 每次开机在覆写新日志之前，内核自动将**上一次开机的内核日志**一次性快照到内存，直接暴露为只读节点 **`/proc/last_kmsg`**（无后台轮询、无额外唤醒、零运行时功耗）。
- 遇到冷启黑屏或内核挂死后，直接强制重启进 Fedora 即可读取上次断电前的内核输出：

```sh
cat /proc/last_kmsg                  # 读取上一次开机的完整内核日志（覆盖挂载根分区前的早期阶段）
tail -n 100 /proc/last_kmsg          # 快速查看强制重启前最后 100 行
dmesg | grep sec-kernel-log          # 查看本次快照保留的字节数与 boot_count
```

如需排查进系统之后的用户态/桌面问题，可按需临时开关持久化 `journald`：

```sh
sudo /usr/libexec/gts9wifi-logging on   # 临时开启磁盘日志（重启后可用 journalctl -b -1 查看）
sudo /usr/libexec/gts9wifi-logging off  # 抓完现场后切回纯内存日志
```

---

## 自己构建

Fork下来然后每个Action CI都触发一遍即可。

---

## 前人栽树后人乘凉

- 感谢[Azkali](https://github.com/Azkali)对这个平板的的主线化工作，以及对系统固件的慷慨提供。
- 感谢[agcarbajo](https://github.com/agcarbajo)在他的Tab S9 Ultra仓库的辛勤耕耘。这个仓库的功能修复很大一部分来源于此。

---

## License

MIT — see [LICENSE](LICENSE). Files under `kernel/` are kernel sources and
carry their own SPDX identifiers (GPL-2.0 for drivers, BSD-3-Clause for device
trees); those identifiers govern those files.