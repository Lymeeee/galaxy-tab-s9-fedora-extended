use crate::sys::fs::SysRoot;
use crate::sys::input::{
    find_all_event_devices, find_event_device, open_readonly_nonblock, read_events_sync, EV_KEY,
    EV_SW, KEY_POWER, SW_LID,
};
use crate::system::charger_font::{
    BakedGlyph, FEDORA_LOGO_H, FEDORA_LOGO_RGBA_RLE, FEDORA_LOGO_W, GLYPHS_BIG, GLYPHS_PCT,
    GLYPHS_WATTS, RLE_DATA,
};
use crate::system::hbm_guard::BL_POWER_NODE;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const BAT_CAP_NODE: &str = "/sys/class/power_supply/sm5714-battery/capacity";
const BAT_STATUS_NODE: &str = "/sys/class/power_supply/sm5714-battery/status";
const BAT_VOLT_NODE: &str = "/sys/class/power_supply/sm5714-battery/voltage_now";
const BAT_CURR_NODE: &str = "/sys/class/power_supply/sm5714-battery/current_now";
const BAT_LIMIT_NODE: &str = "/sys/class/power_supply/sm5714-battery/charge_control_end_threshold";
const USB_ONLINE_NODE: &str = "/sys/class/power_supply/sm5714-usb/online";
const BL_BRIGHTNESS_NODE: &str = "/sys/class/backlight/ae94000.dsi.0/brightness";
const FB_NODE: &str = "/dev/fb0";
const FB_SIZE_NODE: &str = "/sys/class/graphics/fb0/virtual_size";

const SCREEN_ON_SECS: u64 = 6;
const LONG_PRESS_MS: u64 = 1500;
const UNPLUG_POWEROFF_SECS: u64 = 3;
const POWER_REDRAW_INTERVAL_MS: u64 = 500;
const CHARGER_BRIGHTNESS: &str = "620";

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOPAN_DISPLAY: libc::c_ulong = 0x4606;

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct FbBitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct FbVarScreeninfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: FbBitfield,
    green: FbBitfield,
    blue: FbBitfield,
    transp: FbBitfield,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

impl Default for FbVarScreeninfo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// Detect whether the kernel cmdline indicates a Samsung offline charger boot.
/// Tracks the *last* value of each lpcharge key independently (static
/// cmdline.txt sets them to 0; Samsung ABL appends the live boot flag at the
/// end) and returns true if any key's final value is active.
pub fn parse_lpcharge_cmdline(cmdline: &str) -> bool {
    let mut keys: Vec<(&str, &str)> = Vec::new();
    for tok in cmdline.split_whitespace() {
        let Some((key, val)) = tok.split_once('=') else {
            continue;
        };
        let relevant = key == "lpcharge"
            || key == "androidboot.mode"
            || key.ends_with(".lpcharge")
            || key.ends_with("_lpcharge");
        if !relevant {
            continue;
        }
        if let Some(entry) = keys.iter_mut().find(|(k, _)| *k == key) {
            entry.1 = val;
        } else {
            keys.push((key, val));
        }
    }
    keys.iter().any(|(k, v)| {
        if *k == "androidboot.mode" {
            *v == "charger"
        } else {
            *v == "1"
        }
    })
}

struct Framebuffer {
    file: fs::File,
    width: usize,
    height: usize,
    vinfo: FbVarScreeninfo,
    has_vinfo: bool,
    pixels: Vec<u32>,
}

impl Framebuffer {
    fn open(root: &SysRoot) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.path(FB_NODE))
            .ok()?;

        let mut vinfo = FbVarScreeninfo::default();
        let has_vinfo = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                FBIOGET_VSCREENINFO,
                &mut vinfo as *mut FbVarScreeninfo,
            ) == 0
        };

        let (width, height) = if has_vinfo && vinfo.xres > 0 && vinfo.yres > 0 {
            (vinfo.xres as usize, vinfo.yres as usize)
        } else if let Some(sz) = root.read_trimmed(FB_SIZE_NODE) {
            let mut parts = sz.split(',');
            let w = parts.next().and_then(|s| s.parse().ok()).unwrap_or(2560);
            let h = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1600);
            (w, h)
        } else {
            (2560, 1600)
        };

        let pixels = vec![0u32; width * height];
        Some(Self {
            file,
            width,
            height,
            vinfo,
            has_vinfo,
            pixels,
        })
    }

    fn clear(&mut self) {
        self.pixels.fill(0);
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, rgb: (u8, u8, u8), alpha: f32) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let a = alpha.clamp(0.0, 1.0);
        if a <= 0.001 {
            return;
        }
        let idx = (y as usize) * self.width + (x as usize);
        let dst = self.pixels[idx];
        let dr = ((dst >> 16) & 0xff) as f32;
        let dg = ((dst >> 8) & 0xff) as f32;
        let db = (dst & 0xff) as f32;

        let r = (rgb.0 as f32 * a + dr * (1.0 - a)).round().clamp(0.0, 255.0) as u32;
        let g = (rgb.1 as f32 * a + dg * (1.0 - a)).round().clamp(0.0, 255.0) as u32;
        let b = (rgb.2 as f32 * a + db * (1.0 - a)).round().clamp(0.0, 255.0) as u32;
        self.pixels[idx] = (r << 16) | (g << 8) | b;
    }

    fn flush(&mut self) {
        let bytes = unsafe {
            std::slice::from_raw_parts(
                self.pixels.as_ptr() as *const u8,
                self.pixels.len() * std::mem::size_of::<u32>(),
            )
        };
        if self.file.seek(SeekFrom::Start(0)).is_ok() {
            let _ = self.file.write_all(bytes);
        }
        if self.has_vinfo {
            unsafe {
                libc::ioctl(
                    self.file.as_raw_fd(),
                    FBIOPAN_DISPLAY,
                    &mut self.vinfo as *mut FbVarScreeninfo,
                );
            }
        }
    }
}

/// Smooth anti-aliased circular arc with rounded endcaps (angles in radians, 0 = +X, clockwise).
fn draw_arc(
    fb: &mut Framebuffer,
    cx: f32,
    cy: f32,
    radius: f32,
    start_rad: f32,
    sweep_rad: f32,
    half_w: f32,
    rgb: (u8, u8, u8),
) {
    if sweep_rad <= 0.001 {
        return;
    }
    let full = sweep_rad >= std::f32::consts::TAU - 0.001;
    let pad = half_w + 2.5;
    let min_x = (cx - radius - pad).floor() as i32;
    let max_x = (cx + radius + pad).ceil() as i32;
    let min_y = (cy - radius - pad).floor() as i32;
    let max_y = (cy + radius + pad).ceil() as i32;

    let sx = cx + radius * start_rad.cos();
    let sy = cy + radius * start_rad.sin();
    let end_rad = start_rad + sweep_rad;
    let ex = cx + radius * end_rad.cos();
    let ey = cy + radius * end_rad.sin();

    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        let dy = py - cy;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let dx = px - cx;
            let r = (dx * dx + dy * dy).sqrt();

            let dist = if full {
                (r - radius).abs()
            } else {
                let mut rel = dy.atan2(dx) - start_rad;
                while rel < 0.0 {
                    rel += std::f32::consts::TAU;
                }
                while rel >= std::f32::consts::TAU {
                    rel -= std::f32::consts::TAU;
                }
                if rel <= sweep_rad {
                    (r - radius).abs()
                } else {
                    let ds = ((px - sx).powi(2) + (py - sy).powi(2)).sqrt();
                    let de = ((px - ex).powi(2) + (py - ey).powi(2)).sqrt();
                    ds.min(de)
                }
            };

            let sd = dist - half_w;
            if sd < 1.0 {
                let cov = (0.5 - sd).clamp(0.0, 1.0);
                fb.blend_pixel(x, y, rgb, cov);
            }
        }
    }
}

/// Subtle radial Adwaita glow behind the active progress ring.
fn draw_subtle_ring_glow(
    fb: &mut Framebuffer,
    cx: f32,
    cy: f32,
    radius: f32,
    glow_w: f32,
    rgb: (u8, u8, u8),
    max_alpha: f32,
) {
    let pad = glow_w + 2.0;
    let min_x = (cx - radius - pad).floor() as i32;
    let max_x = (cx + radius + pad).ceil() as i32;
    let min_y = (cy - radius - pad).floor() as i32;
    let max_y = (cy + radius + pad).ceil() as i32;

    for y in min_y..=max_y {
        let dy = y as f32 + 0.5 - cy;
        for x in min_x..=max_x {
            let dx = x as f32 + 0.5 - cx;
            let d = ((dx * dx + dy * dy).sqrt() - radius).abs();
            if d < glow_w {
                let t = 1.0 - d / glow_w;
                fb.blend_pixel(x, y, rgb, t * t * max_alpha);
            }
        }
    }
}

#[inline]
fn point_in_tri(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let d1 = (px - b.0) * (a.1 - b.1) - (a.0 - b.0) * (py - b.1);
    let d2 = (px - c.0) * (b.1 - c.1) - (b.0 - c.0) * (py - c.1);
    let d3 = (px - a.0) * (c.1 - a.1) - (c.0 - a.0) * (py - a.1);
    let has_neg = (d1 < 0.0) || (d2 < 0.0) || (d3 < 0.0);
    let has_pos = (d1 > 0.0) || (d2 > 0.0) || (d3 > 0.0);
    !(has_neg && has_pos)
}

/// Crisp 4x4 supersampled Adwaita lightning bolt centered at (cx, cy).
fn draw_bolt(fb: &mut Framebuffer, cx: f32, cy: f32, h: f32, rgb: (u8, u8, u8)) {
    let s = h / 32.0;
    let t1 = (
        (cx + 2.5 * s, cy - 16.0 * s),
        (cx - 10.5 * s, cy + 1.5 * s),
        (cx + 0.5 * s, cy + 1.5 * s),
    );
    let t2 = (
        (cx - 0.5 * s, cy - 1.5 * s),
        (cx + 10.5 * s, cy - 1.5 * s),
        (cx - 2.5 * s, cy + 16.0 * s),
    );
    let min_x = (cx - 12.0 * s).floor() as i32;
    let max_x = (cx + 12.0 * s).ceil() as i32;
    let min_y = (cy - 17.0 * s).floor() as i32;
    let max_y = (cy + 17.0 * s).ceil() as i32;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let mut hits = 0u32;
            for sy in 0..4 {
                let py = y as f32 + (sy as f32 + 0.5) * 0.25;
                for sx in 0..4 {
                    let px = x as f32 + (sx as f32 + 0.5) * 0.25;
                    if point_in_tri(px, py, t1.0, t1.1, t1.2)
                        || point_in_tri(px, py, t2.0, t2.1, t2.2)
                    {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                fb.blend_pixel(x, y, rgb, hits as f32 / 16.0);
            }
        }
    }
}

fn find_glyph(table: &[BakedGlyph], ch: char) -> Option<&BakedGlyph> {
    table.iter().find(|g| g.ch == ch)
}

fn draw_baked_glyph(
    fb: &mut Framebuffer,
    g: &BakedGlyph,
    base_x: i32,
    base_y: i32,
    rgb: (u8, u8, u8),
) {
    let w = g.width as usize;
    let h = g.height as usize;
    if w == 0 || h == 0 || g.rle_len == 0 {
        return;
    }
    let x0 = base_x + g.x_off as i32;
    let y0 = base_y + g.y_off as i32;
    let start = g.rle_offset as usize;
    let end = start + g.rle_len as usize;
    let mut idx = 0usize;

    for pair in RLE_DATA[start..end].chunks_exact(2) {
        let count = pair[0] as usize;
        let alpha = pair[1];
        if alpha == 0 {
            idx += count;
        } else {
            let af = alpha as f32 / 255.0;
            for _ in 0..count {
                let gx = (idx % w) as i32;
                let gy = (idx / w) as i32;
                fb.blend_pixel(x0 + gx, y0 + gy, rgb, af);
                idx += 1;
            }
        }
    }
}

fn draw_fedora_logo(fb: &mut Framebuffer, center_x: f32, center_y: f32) {
    let x0 = (center_x - FEDORA_LOGO_W as f32 * 0.5).round() as i32;
    let y0 = (center_y - FEDORA_LOGO_H as f32 * 0.5).round() as i32;
    let mut idx = 0usize;
    for chunk in FEDORA_LOGO_RGBA_RLE.chunks_exact(5) {
        let count = chunk[0] as usize;
        let a = chunk[4];
        if a == 0 {
            idx += count;
        } else {
            let rgb = (chunk[1], chunk[2], chunk[3]);
            let af = a as f32 / 255.0;
            for _ in 0..count {
                let lx = (idx % FEDORA_LOGO_W) as i32;
                let ly = (idx / FEDORA_LOGO_W) as i32;
                fb.blend_pixel(x0 + lx, y0 + ly, rgb, af);
                idx += 1;
            }
        }
    }
}

fn measure_baked_string(table: &[BakedGlyph], text: &str, tracking: i32) -> (i32, i32, i32, i32) {
    let mut cur = 0i32;
    let mut min_x = i32::MAX;
    let mut max_x = i32::MIN;
    let mut min_y = i32::MAX;
    let mut max_y = i32::MIN;
    let chars: Vec<char> = text.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        let Some(g) = find_glyph(table, ch) else {
            continue;
        };
        if g.width > 0 {
            min_x = min_x.min(cur + g.x_off as i32);
            max_x = max_x.max(cur + g.x_off as i32 + g.width as i32);
            min_y = min_y.min(g.y_off as i32);
            max_y = max_y.max(g.y_off as i32 + g.height as i32);
        }
        cur += g.advance as i32;
        if i + 1 < chars.len() {
            cur += tracking;
        }
    }
    if min_x > max_x {
        (0, cur, 0, 0)
    } else {
        (min_x, max_x, min_y, max_y)
    }
}

/// Format charging power cleanly: integer watts at >= 10 W ("38 W"),
/// 0.1 W resolution below 10 W ("7.5 W"), or None when < 0.5 W / not charging.
fn quantize_watts_tenths(charging: bool, watts: Option<f64>) -> Option<u16> {
    if !charging {
        return None;
    }
    let w = watts?;
    if !w.is_finite() || w < 0.5 {
        return None;
    }
    if w >= 10.0 {
        Some((w.round() as u16) * 10)
    } else {
        Some((w * 10.0).round() as u16)
    }
}

fn format_watts_tenths(tenths: u16) -> String {
    if tenths >= 100 {
        format!("{} W", tenths / 10)
    } else {
        format!("{}.{} W", tenths / 10, tenths % 10)
    }
}

/// Render the minimal Fedora / GNOME Shell Adwaita offline charging frame.
fn render_charging_frame(
    fb: &mut Framebuffer,
    capacity: u8,
    charging: bool,
    reached_limit: bool,
    watts_tenths: Option<u16>,
) {
    fb.clear();

    let w = fb.width as f32;
    let h = fb.height as f32;
    let cx = w * 0.5;
    let cy = h * 0.5 - 100.0;

    let cap = capacity.min(100);
    let ring_r = 420.0_f32;
    let ring_hw = 22.0_f32;

    // Adwaita + Fedora semantic palette.
    let track_rgb = (31u8, 31u8, 31u8);
    let accent_rgb = if reached_limit || cap >= 100 {
        (81u8, 162u8, 218u8) // Fedora Blue (#51a2da)
    } else if cap <= 10 {
        (237u8, 51u8, 59u8) // Adwaita Red (#ed333b)
    } else if cap <= 20 {
        (246u8, 211u8, 45u8) // Adwaita Yellow (#f6d32d)
    } else {
        (51u8, 209u8, 122u8) // Adwaita Green (#33d17a)
    };

    // Subtle radial halo + dark track + crisp progress arc from 12 o'clock.
    if cap > 0 {
        draw_subtle_ring_glow(fb, cx, cy, ring_r, 80.0, accent_rgb, 0.09);
    }
    draw_arc(
        fb,
        cx,
        cy,
        ring_r,
        0.0,
        std::f32::consts::TAU,
        ring_hw,
        track_rgb,
    );
    if cap > 0 {
        let sweep = std::f32::consts::TAU * (cap as f32 / 100.0);
        draw_arc(
            fb,
            cx,
            cy,
            ring_r,
            -std::f32::consts::FRAC_PI_2,
            sweep,
            ring_hw,
            accent_rgb,
        );
    }

    let show_bolt = charging && !reached_limit && cap < 100;
    let show_watts = if reached_limit || cap >= 100 {
        None
    } else {
        watts_tenths
    };
    let has_subrow = show_bolt || show_watts.is_some();

    // Real Adwaita Sans percentage centered optically inside the ring.
    let num_str = format!("{cap}");
    let pct_gap = 12i32;
    let num_adv: i32 = num_str
        .chars()
        .filter_map(|c| find_glyph(GLYPHS_BIG, c))
        .map(|g| g.advance as i32)
        .sum();
    let first_xoff = num_str
        .chars()
        .next()
        .and_then(|c| find_glyph(GLYPHS_BIG, c))
        .map(|g| g.x_off as i32)
        .unwrap_or(0);
    let mut dig_y0 = i32::MAX;
    let mut dig_y1 = i32::MIN;
    for ch in num_str.chars() {
        if let Some(g) = find_glyph(GLYPHS_BIG, ch) {
            dig_y0 = dig_y0.min(g.y_off as i32);
            dig_y1 = dig_y1.max(g.y_off as i32 + g.height as i32);
        }
    }
    if dig_y0 > dig_y1 {
        dig_y0 = -160;
        dig_y1 = 0;
    }

    let pct_glyph = find_glyph(GLYPHS_PCT, '%');
    let max_x = if let Some(pg) = pct_glyph {
        num_adv + pct_gap + pg.x_off as i32 + pg.width as i32
    } else {
        num_adv
    };
    let pct_center_y = if has_subrow { cy - 44.0 } else { cy };
    let start_x = (cx - (first_xoff + max_x) as f32 * 0.5).round() as i32;
    let base_y = (pct_center_y - (dig_y0 + dig_y1) as f32 * 0.5).round() as i32;

    let mut cur_x = start_x;
    for ch in num_str.chars() {
        if let Some(g) = find_glyph(GLYPHS_BIG, ch) {
            draw_baked_glyph(fb, g, cur_x, base_y, (255, 255, 255));
            cur_x += g.advance as i32;
        }
    }
    if let Some(pg) = pct_glyph {
        draw_baked_glyph(fb, pg, cur_x + pct_gap, base_y, (255, 255, 255));
    }

    // Inline status row inside the ring below percentage: "[bolt] 38 W".
    let row_cy = cy + 138.0;
    let bolt_h = 44.0_f32;
    let bolt_w = 21.0_f32 * (bolt_h / 32.0);
    let bolt_gap = 16.0_f32;
    let tracking = 2i32;

    match (show_bolt, show_watts) {
        (true, Some(tenths)) => {
            let watts_str = format_watts_tenths(tenths);
            let (w_min, w_max, w_y0, w_y1) =
                measure_baked_string(GLYPHS_WATTS, &watts_str, tracking);
            let text_w = (w_max - w_min) as f32;
            let row_w = bolt_w + bolt_gap + text_w;
            let row_left = cx - row_w * 0.5;

            draw_bolt(fb, row_left + bolt_w * 0.5, row_cy, bolt_h, accent_rgb);

            let mut wx = (row_left + bolt_w + bolt_gap - w_min as f32).round() as i32;
            let wy = (row_cy - (w_y0 + w_y1) as f32 * 0.5).round() as i32;
            for ch in watts_str.chars() {
                if let Some(g) = find_glyph(GLYPHS_WATTS, ch) {
                    draw_baked_glyph(fb, g, wx, wy, (184, 184, 184));
                    wx += g.advance as i32 + tracking;
                }
            }
        }
        (true, None) => {
            draw_bolt(fb, cx, row_cy, bolt_h, accent_rgb);
        }
        (false, Some(tenths)) => {
            let watts_str = format_watts_tenths(tenths);
            let (w_min, w_max, w_y0, w_y1) =
                measure_baked_string(GLYPHS_WATTS, &watts_str, tracking);
            let mut wx = (cx - (w_min + w_max) as f32 * 0.5).round() as i32;
            let wy = (row_cy - (w_y0 + w_y1) as f32 * 0.5).round() as i32;
            for ch in watts_str.chars() {
                if let Some(g) = find_glyph(GLYPHS_WATTS, ch) {
                    draw_baked_glyph(fb, g, wx, wy, (184, 184, 184));
                    wx += g.advance as i32 + tracking;
                }
            }
        }
        (false, None) => {}
    }

    // Exact Plymouth boot splash Fedora lockup position (y = 0.88 * H).
    draw_fedora_logo(fb, cx, h * 0.88);

    fb.flush();
}

struct BatteryState {
    capacity: u8,
    charging: bool,
    reached_limit: bool,
    online: bool,
    watts_tenths: Option<u16>,
}

fn read_battery_state(root: &SysRoot) -> BatteryState {
    let capacity = root
        .read_i64(BAT_CAP_NODE)
        .unwrap_or(0)
        .clamp(0, 100) as u8;
    let status = root.read_trimmed(BAT_STATUS_NODE).unwrap_or_default();
    let online = root.read_i64(USB_ONLINE_NODE).unwrap_or(0) > 0;
    let limit = root
        .read_i64(BAT_LIMIT_NODE)
        .unwrap_or(100)
        .clamp(50, 100) as u8;
    let charging = online && status.eq_ignore_ascii_case("Charging");
    let reached_limit = capacity >= limit
        || (online
            && (status.eq_ignore_ascii_case("Full")
                || (status.eq_ignore_ascii_case("Not charging")
                    && capacity >= limit.saturating_sub(1))));

    let watts = match (root.read_i64(BAT_VOLT_NODE), root.read_i64(BAT_CURR_NODE)) {
        (Some(v_uv), Some(i_ua)) => Some((v_uv as f64 / 1e6) * (i_ua as f64 / 1e6)),
        _ => None,
    };
    let watts_tenths = quantize_watts_tenths(charging && !reached_limit, watts);

    BatteryState {
        capacity,
        charging,
        reached_limit,
        online,
        watts_tenths,
    }
}

fn is_lid_closed(root: &SysRoot) -> bool {
    let Some(path) = find_event_device(root, |name| name == "Wacom WEZ01 S Pen") else {
        return false;
    };
    let Some(file) = open_readonly_nonblock(&path) else {
        return false;
    };
    let mut buf = [0u8; 4];
    // EVIOCGSW(4): query current EV_SW switch bitmap.
    let req: libc::c_ulong = 0x8000_451b | ((buf.len() as libc::c_ulong) << 16);
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), req, buf.as_mut_ptr()) };
    if rc < 0 {
        return false;
    }
    (buf[0] & (1 << SW_LID)) != 0
}

fn set_screen_on(root: &SysRoot, on: bool) {
    if on {
        let _ = root.write_line(BL_POWER_NODE, "0");
        let _ = root.write_line(BL_BRIGHTNESS_NODE, CHARGER_BRIGHTNESS);
    } else {
        let _ = root.write_line(BL_POWER_NODE, "4");
    }
}

pub fn run_charger(root: &SysRoot, args: &[String]) -> i32 {
    let preview = args.iter().any(|a| a == "--preview");
    let mut fb_opt = None;
    for _ in 0..15 {
        if let Some(fb) = Framebuffer::open(root) {
            fb_opt = Some(fb);
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    let Some(mut fb) = fb_opt else {
        eprintln!("gts9d charger: failed to open {FB_NODE}");
        return 1;
    };

    if preview {
        let st = read_battery_state(root);
        let watts = st.watts_tenths.or(Some(380));
        render_charging_frame(
            &mut fb,
            st.capacity,
            st.charging || st.capacity < 100,
            st.reached_limit,
            watts,
        );
        thread::sleep(Duration::from_secs(5));
        fb.clear();
        fb.flush();
        return 0;
    }

    let mut files: Vec<_> = find_all_event_devices(root)
        .iter()
        .filter_map(open_readonly_nonblock)
        .collect();

    let start_dark = is_lid_closed(root);
    if start_dark {
        fb.clear();
        fb.flush();
        set_screen_on(root, false);
    } else {
        set_screen_on(root, true);
    }
    let mut screen_on = !start_dark;
    let mut screen_deadline = Instant::now() + Duration::from_secs(SCREEN_ON_SECS);
    let mut last_drawn: Option<(u8, bool, bool, Option<u16>)> = None;
    let mut last_draw_at: Option<Instant> = None;
    let mut power_down_since: Option<Instant> = None;
    let mut unplugged_since: Option<Instant> = None;

    loop {
        let now = Instant::now();
        let st = read_battery_state(root);

        // Shut down cleanly if the charger has been unplugged for 3 seconds.
        if st.online {
            unplugged_since = None;
        } else {
            let since = *unplugged_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_secs(UNPLUG_POWEROFF_SECS) {
                fb.clear();
                fb.flush();
                set_screen_on(root, false);
                let _ = Command::new("/usr/bin/systemctl").arg("poweroff").status();
                return 0;
            }
        }

        // Long-press power button (>= 1.5s) boots straight into the desktop.
        if let Some(down_at) = power_down_since {
            if now.duration_since(down_at) >= Duration::from_millis(LONG_PRESS_MS) {
                fb.clear();
                fb.flush();
                let _ = root.write_line(BL_POWER_NODE, "0");
                let _ = Command::new("/usr/bin/systemctl")
                    .args(["isolate", "--no-block", "graphical.target"])
                    .status();
                return 0;
            }
        }

        // Auto-blank OLED after SCREEN_ON_SECS to prevent burn-in.
        if screen_on && now >= screen_deadline {
            fb.clear();
            fb.flush();
            set_screen_on(root, false);
            screen_on = false;
            last_drawn = None;
            last_draw_at = None;
        }

        if screen_on {
            let cur_key = (st.capacity, st.charging, st.reached_limit, st.watts_tenths);
            let must_draw = match last_drawn {
                None => true,
                Some((prev_cap, prev_chg, prev_lim, _))
                    if prev_cap != st.capacity
                        || prev_chg != st.charging
                        || prev_lim != st.reached_limit =>
                {
                    true
                }
                Some(prev) if prev != cur_key => last_draw_at
                    .map(|t| now.duration_since(t) >= Duration::from_millis(POWER_REDRAW_INTERVAL_MS))
                    .unwrap_or(true),
                _ => false,
            };
            if must_draw {
                render_charging_frame(
                    &mut fb,
                    st.capacity,
                    st.charging,
                    st.reached_limit,
                    st.watts_tenths,
                );
                last_drawn = Some(cur_key);
                last_draw_at = Some(now);
            }
        }

        // Poll input events (50ms when awake or holding power, 400ms when blanked).
        let timeout_ms = if screen_on || power_down_since.is_some() {
            50
        } else {
            400
        };

        if files.is_empty() {
            thread::sleep(Duration::from_millis(timeout_ms as u64));
            continue;
        }

        let mut pollfds: Vec<libc::pollfd> = files
            .iter()
            .map(|f| libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();

        let ready = unsafe {
            libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout_ms)
        };
        if ready <= 0 {
            continue;
        }

        for (idx, pfd) in pollfds.iter().enumerate() {
            if (pfd.revents & libc::POLLIN) == 0 {
                continue;
            }
            for ev in read_events_sync(&mut files[idx]) {
                if ev.type_ == EV_KEY && ev.code == KEY_POWER {
                    if ev.value == 1 {
                        power_down_since = Some(Instant::now());
                        if !screen_on {
                            set_screen_on(root, true);
                            screen_on = true;
                            last_drawn = None;
                        }
                        screen_deadline = Instant::now() + Duration::from_secs(SCREEN_ON_SECS);
                    } else if ev.value == 0 {
                        power_down_since = None;
                    }
                } else if ev.type_ == EV_SW && ev.code == SW_LID {
                    if ev.value == 1 {
                        fb.clear();
                        fb.flush();
                        set_screen_on(root, false);
                        screen_on = false;
                        last_drawn = None;
                        last_draw_at = None;
                    } else if ev.value == 0 {
                        set_screen_on(root, true);
                        screen_on = true;
                        last_drawn = None;
                        screen_deadline = Instant::now() + Duration::from_secs(SCREEN_ON_SECS);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lpcharge_cmdline_uses_last_value() {
        assert!(!parse_lpcharge_cmdline(
            "quiet sec_pon_alarm.lpcharge=0 pdic_notifier_module.pdic_param_lpcharge=0"
        ));
        assert!(parse_lpcharge_cmdline(
            "quiet sec_pon_alarm.lpcharge=0 root=UUID=123 sec_pon_alarm.lpcharge=1"
        ));
        assert!(parse_lpcharge_cmdline(
            "quiet pdic_notifier_module.pdic_param_lpcharge=0 pdic_notifier_module.pdic_param_lpcharge=1"
        ));
        assert!(parse_lpcharge_cmdline(
            "quiet pdic_notifier_module.pdic_param_lpcharge=1 nfc_sec.nfc_param_lpcharge=0 sec_pon_alarm.lpcharge=0"
        ));
        assert!(parse_lpcharge_cmdline("quiet androidboot.mode=charger"));
        assert!(parse_lpcharge_cmdline("quiet lpcharge=1"));
        assert!(!parse_lpcharge_cmdline(
            "quiet sec_pon_alarm.lpcharge=1 sec_pon_alarm.lpcharge=0"
        ));
    }

    #[test]
    fn watts_formatting_is_clean() {
        assert_eq!(quantize_watts_tenths(false, Some(38.2)), None);
        assert_eq!(quantize_watts_tenths(true, Some(0.3)), None);
        assert_eq!(quantize_watts_tenths(true, Some(-5.0)), None);
        assert_eq!(
            quantize_watts_tenths(true, Some(7.46)).map(format_watts_tenths),
            Some("7.5 W".to_string())
        );
        assert_eq!(
            quantize_watts_tenths(true, Some(38.4)).map(format_watts_tenths),
            Some("38 W".to_string())
        );
    }
}
