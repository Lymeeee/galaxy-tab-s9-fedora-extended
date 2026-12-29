# 设备控制与电源选项

本系统将 Galaxy Tab S9 的硬件控制项集中放在桌面应用 **Tab9 设置**（`gts9wifi-settings`）以及命令行工具 `/usr/libexec/gts9wifi-device-control` 中，所有配置都会持久化到 `/var/lib/gts9wifi/` 并在开机时由 systemd 自动恢复。

---

## 图形界面（Tab9 设置）

在 GNOME 应用菜单中打开 **Tab9 设置**，主要包含以下几类设置：

- **充电控制**：快速充电（45W PPS）、充电上限 80%、充电旁路、充满后旁路、息屏直充，以及实时电池电压/电流/温度/充电状态监控。
- **亮度与显示**：自动亮度下限保护（避免跌破面板 DC 调光区间进入低频 PWM）、低亮度提醒开关。
- **应用与音效**：扬声器校准与音效相关选项、常用多媒体组件（如安装 RPM Fusion 满血版 `ffmpeg`）。
- **软件仓库与系统保护**：`gts9wifi-protect` 防误删/误升级保护开关、镜像源与语言快捷配置。
- **系统更新与状态**：图形化触发 `gts9wifi-update` 检查/更新用户态组件和内核，以及查看设备与固件状态。

---

## 命令行控制

`gts9wifi-device-control` 控制底层电源开关，普通桌面用户（在 `video` 组内）即可直接调用，无需 `sudo`：

```sh
/usr/libexec/gts9wifi-device-control list                # 列出所有开关及其当前状态
/usr/libexec/gts9wifi-device-control get charge-limit    # 读取某个开关（0 或 1）
/usr/libexec/gts9wifi-device-control set charge-limit 1  # 设置并持久化保存
/usr/libexec/gts9wifi-device-control apply               # 重新应用所有已保存状态
```

---

## 电源开关与底层节点对照

| 开关名 | 默认值 | 说明 | 底层实现 |
|---|---|---|---|
| `fast-charge` | `1`（开） | 允许与充电器握手更高功率（最高 45W PPS），建议使用 5A 线缆 | `/sys/bus/i2c/drivers/sm5714-battery/*/fast_charge` |
| `charge-limit` | `0`（关） | 电池保护：充至 90% 停止充电，跌破 85% 后恢复 | `/sys/bus/i2c/drivers/sm5714-battery/*/charge_limit` |
| `charge-bypass` | `0`（关） | 充电旁路：插电时直接由充电器给系统供电、不经过电池 | `/sys/bus/i2c/drivers/sm5714-battery/*/charge_bypass` |
| `charge-full-bypass` | `1`（开） | 充满后自动切换旁路直供电，电量低于 95% 后恢复充电 | `/var/lib/gts9wifi/charge-full-bypass`（由守护服务监控） |
| `charge-hold` | `1`（开） | 息屏直充：插电息屏时保持 SM5440 PPS 直充，充到 90% 后转入深度休眠 | `/var/lib/gts9wifi/charge-hold` + `sm5440-direct/*/charge_hold` |

udev 规则 `72-gts9wifi-charger-perms.rules` 按驱动名（`sm5714-battery` 和 `sm5440-direct`）自动将对应属性放开给 `video` 组（其中 GDM 息屏充电脚本需访问的节点设为 `0666`）。

---

## 快速充电与直供电说明

- **45W PPS 直充**：SM5714 负责基础开关充电，SM5440（`*-0063`）负责高压大电流 PPS 直充（Direct Charging）。开启 `fast-charge` 且使用支持 9V/11V PPS 的 45W+ 充电器和 5A 线缆时，可自动握手最高约 45W。
- **息屏直充（`charge-hold`）**：由于深度休眠期间 SoC 断电无法维持 PPS 通信，开启此项后，插电锁屏/息屏时会先关闭面板（防烧屏）并保持 PPS 高速直充，充至 90% 后自动释放抑制锁进入深度休眠。
- **离线关机充电**：`gts9wifi-lpcharge-generator` 识别三星 ABL 关机插电启动标志（`*.lpcharge=1`），直接切入轻量的 `gts9wifi-charger.target` 并运行 `gts9d charger`（不拉起桌面与网络栈）：纯黑 OLED 上显示 Adwaita 电量环、实时充电功率与底部 Fedora 标志，达到设定的充电上限/充满时自动切换 Fedora 蓝；6 秒无操作自动息屏防烧屏，合盖插电自动保持黑屏；短按电源键或开盖亮屏查看，长按电源键 ≥1.5 秒直接切入 `graphical.target` 进桌面，拔出充电器 3 秒自动关机。

---

## 如果某个开关不可用

1. 确认当前用户属于 `video` 组（执行 `id` 查看）。
2. 检查对应内核 sysfs 节点是否存在：
   ```sh
   ls -l /sys/bus/i2c/drivers/sm5714-battery/*/fast_charge /sys/bus/i2c/drivers/sm5714-battery/*/charge_limit /sys/bus/i2c/drivers/sm5714-battery/*/charge_bypass
   ```
3. 如节点权限仍为 `root:root 0644`，可重新触发 udev 规则：
   ```sh
   sudo udevadm trigger -s i2c
   ```
