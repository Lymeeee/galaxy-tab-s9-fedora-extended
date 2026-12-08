# 在 Galaxy Tab S9 Wi-Fi (SM-X710) 上安装 Fedora

本文记录从“已解锁 Bootloader + 刷入 TWRP”的 SM-X710 到正常进入 Fedora 44 GNOME 桌面的完整流程。

系统直接安装在**内置存储**上：脚本会将 `userdata` 分区格式化为单个 ext4 分区并写入与启动参数匹配的根分区 UUID，日常使用不需要插 microSD 卡。用 `mk-sd-card.sh` 制作的同 UUID SD 卡可作为救援卡使用——**切勿在内置存储和救援 SD 卡同时存在时开机**（UUID 冲突会导致挂载错根分区）。

### 分区布局说明

- **引导链分区**（`boot`、`init_boot`、`vendor_boot`、`dtbo`）：存放本仓库构建的 Android boot-image-v4 引导包，包含主线内核（当前为 `7.3.6-gts9wifi`）、设备树 DTB、dracut initramfs 以及内核启动参数（`root=UUID=… rw`）。
- **`userdata` 分区**（约 105 GB）：存放完整的 Fedora 根文件系统（单 ext4 分区）。

> [!CAUTION]
> **安装过程会彻底清空平板上的安卓数据**（原厂 f2fs 分区会被重新格式化）。本脚本不会触碰 `super`、EFS 或 Recovery 分区，之后仍可通过 TWRP 的 *Format Data* 或 Odin 线刷官方固件退回安卓。

---

## 准备工作

1. **已解锁 Bootloader 且刷入可用 TWRP 的 SM-X710 平板**（解锁 BL 与刷入 TWRP 请自行提前完成）。
2. **一台装有 `adb` 的电脑**（Linux 推荐，macOS 也可以，实在不行安卓手机装 Termux 也能凑合），通过 USB 连接平板并克隆本仓库。
3. **固件文件**：如果你直接使用 Releases 里的成品 rootfs，固件已经打包好了，不需要单独提取；仅在自己从头构建 rootfs 时才需要从平板原厂分区（`apnhlos`、`dsp`、`persist`）提取固件，否则 Wi-Fi、蓝牙、音频和 ADSP 无法工作。

---

## 1. 获取或构建 rootfs

**最省事的方式**：直接从 [Releases](https://github.com/Lymeeee/galaxy-tab-s9-fedora-extended/releases) 下载现成的 rootfs 压缩包（`rootfs-f44-gnome-…`，约 1.8 GB）。它已经内置了 GNOME 桌面、设备用户态组件、固件以及与引导包匹配的内核模块，下载完直接看第 2 步。

**自行构建**（推荐在 GitHub Actions 里手动运行 **Fedora rootfs** workflow；或在本地 arm64 Fedora 容器中执行）：

```sh
./rootfs/fetch-local-assets.sh
podman run --rm -it -v "$PWD:/work:Z" -w /work quay.io/fedora/fedora:44 \
    ./rootfs/build-rootfs.sh
```

可选环境变量：
- `GTS9_USER`：指定首次启动的用户名（默认 `fedora`）。
- `local-assets/ssh-key.pub`：若存在则自动写入授权公钥。
- `GTS9_DESKTOP=core`：构建精简无桌面调试镜像。

---

## 2. 通过 TWRP 将 rootfs 写入内置存储

将平板关机后按住 **音量上 + 电源键** 直到越过三星 Logo 进入 TWRP，连接 USB，在电脑端运行：

```sh
./rootfs/mk-internal-storage.sh <路径>/gts9wifi-fedora-44-rootfs.tar.gz
```

脚本会自动完成以下检查与操作：
1. 校验设备处于 Recovery 模式，核对代号（`gts9`/`gts9wifi`）与型号（`SM-X710`）。
2. 按分区标签定位 `userdata` 并检查容量，打印清空数据警告，要求手动输入 **`DESTROY`** 后才开始格式化。
3. **在格式化前尝试抢救原厂指纹校准文件**（安卓 `/data/vendor/biometrics/meta/egoptbds.dat`）并自动拷入新 rootfs——EgisTec EL721 光学指纹传感器依赖每台机器独有的校准数据，缺少它无法录入指纹。如果原安卓 `userdata` 已加密或已被清空，脚本会提示警告并继续安装。
4. 若本地存在 `local-assets` 补充资源（固件、内核模块、SSH 公钥），会一并注入（成品 release 压缩包已自带前三项）。
5. 不会触碰其他任何分区，也不会自动重启平板。

> rootfs 是在无 SELinux 环境下打包的，因此**首次开机时会自动对全盘进行 SELinux relabel**（耗时几分钟）并自动重启一次，属正常现象。

---

## 3. 获取内核引导包（Boot Bundle）

从 [Releases](https://github.com/Lymeeee/galaxy-tab-s9-fedora-extended/releases) 的 `latest`（或指定的 `kernel-7.3.6-…` 快照）下载对应的 **TWRP 刷机包**（例如 `gts9wifi-fedora-7.3.6-<build>.zip`）。里面包含严格对齐分区大小的引导镜像以及刷入脚本，并附带校验文件。

---

## 4. 在 TWRP 中刷入引导包

1. 确保平板处于 TWRP（关机后按住 **音量上 + 电源键**；**音量下 + 插 USB** 是 Download/挖煤模式，不是这里要进的）。
2. 从电脑推送刷机包到平板：
   ```sh
   adb push gts9wifi-fedora-7.3.6-<build>.zip /tmp/inst.zip
   ```
3. 在 TWRP 中选择 *Install* → `/tmp/inst.zip`（或者直接命令行运行 `adb shell twrp install /tmp/inst.zip`）。
   刷入脚本会校验机型与每个分区大小，只写入 `boot`、`init_boot`、`vendor_boot`、`dtbo` 四个分区；不会触碰 `userdata`、`super`、EFS 或 Recovery，也不会破坏已关闭校验的 `vbmeta`。
4. 刷完后在 TWRP 中选择 *Reboot → System*。

---

## 5. 首次启动与初始化

- **拔掉所有插着的救援 microSD 卡**（避免与内置 `userdata` 的根分区 UUID 冲突）。
- 首次启动耗时约 1–2 分钟：除了全盘 SELinux relabel 外，面板冷启动恢复脚本和 WCN Wi-Fi/蓝牙上电流程也会依次执行。
- 根文件系统在写入时已经是满分区容量，无需手动扩容。
- 进入桌面后在 GNOME 设置里连接 Wi-Fi（或终端执行 `nmcli device wifi connect "<SSID>" password "<密码>"`），联网后系统时间会自动同步。
- **首次启动后建议执行一次更新并补装满血版 FFmpeg**：
  ```sh
  sudo gts9wifi-update all      # 同步最新用户态 / mutter(HDR) / VA-API / libcamera / 指纹组件
  sudo gts9wifi-update ffmpeg   # 从 RPM Fusion 安装完整版 ffmpeg（H.264/HEVC/HDR10 硬解）
  ```
  之后重启一次即可让所有组件与原生 MAC 地址全部生效。

---

## 6. 日常更新系统与内核

日常更新不再需要进 TWRP 手动刷包，全部通过内置的 `gts9wifi-update` 完成：

```sh
gts9wifi-update check-all            # 查看所有组件的本地与远端版本
sudo gts9wifi-update all             # 更新 userspace、dynpart、libcamera、vaapi、mutter、fingerprint
sudo gts9wifi-update kernel --flash  # 下载校验并刷入最新内核（配对写入引导分区 + 安装内核 RPM）
```

> [!IMPORTANT]
> `gts9wifi-update all` **永远不会自动刷写内核引导分区**，必须显式运行 `sudo gts9wifi-update kernel --flash`。内核引导分区镜像和根文件系统里的内核 RPM 必须来自同一次构建，否则版本签名不匹配会导致内核模块（包括 Wi-Fi/蓝牙）无法加载。

如需固定或回滚到某个历史内核版本，可加上 `--tag`：

```sh
sudo gts9wifi-update kernel --tag kernel-7.3.6-<YYYYMMDD>.<run> --flash
```

---

## 回滚与退回安卓

- **内核回滚**：保留上一版 TWRP 刷机包（或通过 `--tag` 重刷），只覆盖四个引导分区，不会动 `userdata` 里的数据。
- **系统救砖**：用 `rootfs/mk-sd-card.sh` 制作一张救援 microSD 卡即可临时启动（注意不要在内置根分区正常时同时插着救援卡启动）。
- **退回安卓**：在 TWRP 中执行 *Format Data* 恢复 f2fs，再刷回官方固件（或直接用 Odin 完整线刷官方五件套）。

---

## 首次启动注意事项

- **蓝牙与 Wi-Fi 原生 MAC 需要多重启一次生效**：首次刷入新引导包后，系统会从 EFS 提取本机原生蓝牙与 Wi-Fi MAC 并写入 DTB，下一次重启起生效。
- **关机充电未实现**：关机状态下插充电器会直接开机进入系统；若屏幕自动黑屏，是触发了烧屏保护，按一下电源键即可亮屏。
- `/vendor`（安卓 `super` 分区）默认**不挂载**。
- SELinux 在首次全盘 relabel 完成后即自动以 **enforcing** 模式运行。

更多问题与细节见 [已知问题 (docs/Known-Issues.md)](docs/Known-Issues.md)。
