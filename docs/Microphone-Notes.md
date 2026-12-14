# Galaxy Tab S9 (SM-X710) 麦克风排查与配置笔记

记录日期：2026-12-12

## 1. 硬件麦克风布局与 DMIC 映射

Galaxy Tab S9 没有独立的 WCD938x / WSA88xx SoundWire 编解码器，内置麦克风为数字 PDM 麦克风（DMIC），直接接入高通 SM8550 的 **LPASS VA Macro**（捕获链路 `MultiMedia3` ← `VA_CODEC_DMA_TX_0`）。

对照三星原厂 Android 音频配置 `/vendor/etc/audio/sku_kalama/mixer_paths.xml` 并通过 ALSA 实测 8 路 DMIC，确认本机物理上共有 **3 颗独立麦克风**，分别挂在 3 组 DMIC 总线的**奇数通道**上：

| 逻辑通道 | DMIC 总线 | 原厂路径名 | 物理位置（横屏面对屏幕） | 实测状态 |
| --- | --- | --- | --- | --- |
| `DMIC1` | `dmic01` | `main-mic` | 长边顶部左侧 | 正常收音（高灵敏度） |
| `DMIC3` | `dmic23` | `sub-mic` | 短边 | 正常收音（高灵敏度） |
| `DMIC5` | `dmic45` | `3rd-mic` | 长边顶部右侧 | 正常收音（环境拾音与 DMIC1 一致，近距离触碰开孔反应偏小） |
| `DMIC6` / `DMIC7` | `dmic67` | (`4th-mic`) | 无（未焊接） | 实测纯 `0` |

内核设备树 `kernel/files/sm8550-samsung-gts9wifi.dts` 中的 `&lpass_vamacro` 已启用 `dmic01_default`、`dmic23_default`、`dmic45_default`、`dmic67_default` 引脚复用、`4.8 MHz` DMIC 时钟及 `vreg_l10b_1p8` 偏置供电，因此 **3 颗麦在内核层面均已就绪**。

---

## 2. 原配置只有 1 颗麦生效的原因

原有 ALSA UCM2 配置 `HiFi.conf` 中，`SectionDevice."Mic"` 的路由为：

```text
VA DMIC MUX0 = DMIC0
VA DMIC MUX1 = DMIC1
```

由于 `DMIC0` 和 `DMIC1` 共用同一根 `dmic01` 数据线（分别在时钟上升沿/下降沿采样），而该数据线上只连接了 1 颗物理麦克风（`DMIC1`），导致：

1. 左右声道实际读到的是同一颗 `DMIC1` 的 PDM 流（实测左右声道相关性 **`+1.000`**，几乎逐采样点完全相同），表现为“双声道但只有顶边左麦有声音”。
2. 另外两颗物理麦克风 `DMIC3` 和 `DMIC5` 未被路由到任何 decimator，处于闲置状态。

---

## 3. 原厂 Android 路由与增益实测

### 3.1 原厂 `/vendor/etc/audio/sku_kalama/mixer_paths.xml` 参考
- 通道映射：`main-mic = DMIC1`、`sub-mic = DMIC3`、`3rd-mic = DMIC5`。
- 立体声录音/录像（`rec-stereo-mic`、`unprocessed-stereo-mic`、`camcorder-multi-mic`）：使用 `DMIC1` + `DMIC3`（2 声道）。
- 多麦/HDR 录音（`unprocessed-three-mic`、`unprocessed-hdr-mic-*`、`loopback-*`）：3 路均采用**相同增益**（`84` / `0 dB` 或 `80`），由上层 DSP 算法处理降噪、波束成形或方向合成。
- `echo-3rd-mic` 测试路径单独给 `DMIC5` 设了 `105`（比 `echo-main-mic`/`echo-sub-mic` 的 `95` 高 `+10 dB`）。

### 3.2 Linux 下 `VA_DEC*` 增益实测
`VA_DEC0` / `VA_DEC1` / `VA_DEC2` 的控制范围为 `0–124`，其中 `84 = 0.00 dB`，步进 `1.00 dB`；UCM 默认 `80%` 对应 `99`（`+15.00 dB`）。

在固定左声道 `DMIC1 @ 99 (80%)` 的情况下测试右声道 `DMIC5` 的环境音 RMS：

| 左声道 (`DMIC1`) | 右声道 (`DMIC5`) | 说明 |
| --- | --- | --- |
| `99` (`+15 dB`): `rms = 28.5` | `99` (`+15 dB`): `rms = 30.5` | 左右环境拾音基本一致 |
| `99` (`+15 dB`): `rms = 7.5` | `105` (`+21 dB`): `rms = 15.2` | 右声道明显偏大（约 2×） |
| `99` (`+15 dB`): `rms = 41.9` | `109` (`+25 dB`): `rms = 161.9` | 右声道过响（约 3.8×） |

结论：**`DMIC1` 与 `DMIC5` 保持同等增益（`80%` / `99`）即可**，无需给 `DMIC5` 额外加 `+10 dB`。

---

## 4. 最终配置（横屏对称真立体声）

采用横屏面对屏幕时的对称双麦方案：
- **左声道（`DEC0` / FL）**：`DMIC1`（顶边左），`VA_DEC0 Volume = 80%`
- **右声道（`DEC1` / FR）**：`DMIC5`（顶边右），`VA_DEC1 Volume = 80%`
- 短边 `DMIC3` 暂不启用（如需等触碰灵敏度或对照原厂立体声方案，可改用 `DMIC1` + `DMIC3`）。

切换后实测：
- `Left (DMIC1 @ 80%)`: `rms = 97.7`
- `Right (DMIC5 @ 80%)`: `rms = 99.5`
- 左右声道相关性：**`+0.573`**（从 `+1.000` 变为真正的双麦立体声）

### 相关文件与部署命令

已更新仓库内两份 UCM 配置：
- `userspace/tree/usr/share/alsa/ucm2/Qualcomm/sm8550/GTS9/HiFi.conf`
- `rootfs/overlay/usr/share/alsa/ucm2/Qualcomm/sm8550/GTS9/HiFi.conf`

同步到当前系统并重启音频服务：

```bash
sudo cp /home/lyme/tab-s9-fedora-extended/repo/userspace/tree/usr/share/alsa/ucm2/Qualcomm/sm8550/GTS9/HiFi.conf \
        /usr/share/alsa/ucm2/Qualcomm/sm8550/GTS9/HiFi.conf
systemctl --user restart wireplumber pipewire
```
