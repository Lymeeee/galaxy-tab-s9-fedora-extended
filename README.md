> [!IMPORTANT]
> ### 开宗明义：完全可以日用。
> ### 严重警告：安装Linux需要解锁BL，需要一个可以用的Recovery，而且安装时会清空你平板上的的所有数据。运行安装脚本需要一台Linux系统的电脑，或者mac也行，实在不行安卓手机装个termux也不是不能跑

---


## 状态

我自己在用，所以说稳定性没必要担心，哪里不能用的话我比你还急

| 硬件/功能 | 状态 |
|---|---|
| CPU | 正常 |
| GPU | 正常（视频硬解所有软件都能调用；需要在杂项设置里手动安装满血版ffmpeg） |
| WLAN | 正常 |
| 蓝牙 | 正常 |
| 休眠 | 正常（Deep Suspend，实测休眠耗电比安卓少一丢丢） |
| 扬声器 | 正常（有内置调音，有扬声器保护） |
| 震动 | 正常（但好像也没什么用处） |
| 相机和闪光灯 | 正常（闪光灯不想修） |
| 充电 | 最高可以握手45W PPS（可开启满电自动直供电） |
| 屏幕 | 正常（HDR也实现了） |
| 官方皮套键盘 | 正常（合盖休眠开盖唤醒也正常） |
| USBC接口 | USB3.2 10G（DP Alt视频输出正常） |
| 传感器 | 正常 |
| 指纹 | 仅限于能用（适配非常感人） |
| NPU | 确定这玩意有用么?暂时不想修 |
| SE linux | 正常 |
| S Pen | 正常（写写画画/悬停/4096压感/倾斜/充电与拔出弹窗/蓝牙电量/蓝牙按键） |

  注意：关机充电我没做，插入充电器直接开机属于正常，如果黑屏的话是触发烧屏保护了，按一下电源键解除即可

---

## 镜像与更新

所有预构建产物都在 [Releases](https://github.com/Lymeeee/galaxy-tab-s9-fedora-extended/releases) 中发布：

- **`latest`** — 滚动更新频道，`gts9wifi-update` 默认从这里拉取：包含最新的 `gts9wifi-userspace`、`gts9wifi-dynpart`、`libcamera`、`qcom-va-driver`（VA-API 视频硬解）、`mutter`（内置屏 HDR/EDR）以及当前内核配对包（RPM + TWRP 刷机包），旧版本会自动清理。
- **`kernel-7.3.6-<YYYYMMDD>.<run>`** — 不可变内核快照（包含内核 RPM、TWRP 刷机包 `gts9wifi-fedora-7.3.6-<build>.zip`、`BUILD-METADATA.txt` 和校验文件），可用于通过 `gts9wifi-update kernel --tag ...` 固定或回滚到指定内核版本。
- **`rootfs-…`** — 开箱即用的 Fedora 44 GNOME 根文件系统压缩包（约 1.8 GB），内置 GNOME 桌面、设备用户态组件、固件和对应内核模块。
- **`gts9wifi-fingerprint-…`** — 光学指纹安全运行环境与 `libfprint` 驱动包，由更新工具按需拉取。

完整安装步骤见 [安装指南 (INSTALL.md)](INSTALL.md)。系统装好后的日常更新命令：

```sh
gts9wifi-update check-all            # 检查所有组件的本地/远端版本
sudo gts9wifi-update all             # 更新 userspace / mutter / vaapi / libcamera / 指纹等（不含内核）
sudo gts9wifi-update ffmpeg          # 从 RPM Fusion 安装满血版 ffmpeg（H.264/HEVC/HDR10）
sudo gts9wifi-update kernel --flash  # 更新并刷入新内核（boot/init_boot/vendor_boot/dtbo + 内核 RPM）
```

更多技术细节和说明文档见 `docs/`：
- [设备控制与电源选项](docs/Device-Controls.md)
- [硬件适配笔记](docs/Hardware-Notes.md)
- [已知问题与修复记录](docs/Known-Issues.md)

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