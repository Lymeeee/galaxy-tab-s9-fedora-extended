// SPDX-License-Identifier: GPL-2.0-only
/*
 * DRM panel driver for the Samsung AMSA10FA01 (Anapass ANA38407 DDIC) as fitted
 * to the Galaxy Tab S9 Wi-Fi (SM-X710, "gts9wifi").
 *
 * 2560x1600 command-mode DSI panel, 4 lanes, DSC 1.1 (2 slices 1280x100, 8bpp).
 * The DCS init/exit sequences and timings were recovered from the Samsung
 * open-source drop (opensource.samsung.com, SM-X710_EUR_16) panel data file and
 * from the stock DTBO; see docs/panel-ana38407-bringup.md.  Samsung's
 * proprietary gamma/VRR/ACL/mdnie machinery is intentionally NOT ported: the
 * DPU switches refresh rate by mode-set, and brightness goes through the
 * standard DCS 0x51 path.
 *
 * The optical-fingerprint machinery IS ported, from the Tab S9 Ultra port's
 * copy of this driver: the under-display Egis EL721 needs Samsung's short-lived
 * fingerprint HBM sequence (DCS 0x53/0x51 plus the 0xB0/0xE0 indirect
 * registers), the panel's module cell id (DCS 0xA1 RX_MODULE_INFO, which the
 * fingerprint TA binds the optical calibration to), and a watchdog that returns
 * the panel to normal brightness if userspace forgets.  Both boards carry the
 * same revision-D ANA38407, so the register sequences are shared; the
 * board-specific parts of this driver (init sequence, timing modes, DSC config,
 * panel rails, compatible string) remain gts9wifi's own.
 */

#include <linux/backlight.h>
#include <linux/delay.h>
#include <linux/gpio/consumer.h>
#include <linux/input.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/panel_ana38407.h>
#include <linux/regulator/consumer.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/workqueue.h>

#include <drm/display/drm_dsc.h>
#include <drm/display/drm_dsc_helper.h>
#include <drm/drm_mipi_dsi.h>
#include <drm/drm_modes.h>
#include <drm/drm_panel.h>

/*
 * DCS 0x51 carries 11 significant bits on this DDIC, not 12: Samsung's own
 * power-on sequence programs 0x07ff as "full brightness", and anything with bit
 * 11 set wraps back to the bottom of the range.  Declaring 4095 made the
 * desktop's slider sweep the panel from dark to bright twice.
 */
#define ANA38407_MAX_DBV		0x07ff
#define ANA38407_BL_LEVELS		256

/*
 * Samsung's NORMAL_CANDELA_MAP from the panel data file: platform level (the
 * 0..255 brightness the desktop sets) -> WRDISBV -> luminance.  The DDIC's
 * own curve is very non-linear at the low end, so mapping the slider straight
 * to 0..2047 made the darkest settings far too bright and wasted most of the
 * range.  This is the stock curve (level 0 = 2 cd/m2, level 255 = 420 cd/m2).
 */
static const u16 ana38407_normal_dbv[ANA38407_BL_LEVELS] = {
	10, 12, 14, 16, 19, 22, 26, 29,
	33, 36, 40, 44, 48, 53, 57, 61,
	66, 70, 75, 80, 84, 89, 94, 99,
	104, 110, 115, 120, 125, 131, 136, 142,
	147, 153, 158, 164, 170, 176, 182, 187,
	193, 199, 205, 211, 218, 224, 230, 236,
	242, 249, 255, 261, 268, 274, 281, 287,
	294, 301, 307, 314, 321, 327, 334, 341,
	348, 355, 362, 369, 376, 383, 390, 397,
	404, 411, 418, 425, 432, 440, 447, 454,
	462, 469, 476, 484, 491, 499, 506, 514,
	521, 529, 536, 544, 551, 559, 567, 575,
	582, 590, 598, 606, 613, 621, 629, 637,
	645, 653, 661, 669, 677, 685, 693, 701,
	709, 717, 726, 734, 742, 750, 758, 767,
	775, 783, 791, 800, 808, 817, 825, 833,
	842, 850, 859, 867, 876, 884, 893, 901,
	910, 919, 927, 936, 944, 953, 962, 971,
	979, 988, 997, 1006, 1014, 1023, 1032, 1041,
	1050, 1059, 1068, 1077, 1086, 1095, 1104, 1113,
	1122, 1131, 1140, 1149, 1158, 1167, 1176, 1185,
	1194, 1203, 1213, 1222, 1231, 1240, 1250, 1259,
	1268, 1277, 1287, 1296, 1305, 1315, 1324, 1334,
	1343, 1352, 1362, 1371, 1381, 1390, 1400, 1409,
	1419, 1428, 1438, 1447, 1457, 1467, 1476, 1486,
	1495, 1505, 1515, 1524, 1534, 1544, 1554, 1563,
	1573, 1583, 1593, 1603, 1612, 1622, 1632, 1642,
	1652, 1662, 1672, 1681, 1691, 1701, 1711, 1721,
	1731, 1741, 1751, 1761, 1771, 1781, 1791, 1801,
	1812, 1822, 1832, 1842, 1852, 1862, 1872, 1882,
	1893, 1903, 1913, 1923, 1934, 1944, 1954, 1964,
	1975, 1985, 1995, 2006, 2016, 2026, 2037, 2047,
};
/* One UI enrollment reports HBM platform level 385 (WRDISBV 1623, 634 cd/m2),
 * while full HBM is 2047 (900 cd/m2).  Default FOD to 1808 (~750 cd/m2) for
 * stronger optical SNR, and expose fod_brightness as RW (1282..2047) for
 * runtime tuning without rebuilding the kernel.
 */
#define ANA38407_FOD_BRIGHTNESS		1808
#define ANA38407_FOD_WATCHDOG_MS	15000
#define ANA38407_FOD_SETTLE_MS		35

/*
 * HDR / outdoor HBM luminance range (0x53 0xe0).  Samsung's HBM table places
 * 634 cd/m2 at WRDISBV 1623 and 900 cd/m2 at WRDISBV 2047; extrapolating at
 * the same slope gives 1282 at the 420 cd/m2 Normal/HBM handoff.
 * HBM is lease-based: userspace must renew within ANA38407_HBM_WATCHDOG_MS
 * or the panel drops back to Normal mode automatically.
 */
#define ANA38407_NORMAL_MIN_NITS	2
#define ANA38407_NORMAL_MIN_DBV		10
#define ANA38407_NORMAL_MAX_NITS	420
#define ANA38407_HBM_MIN_NITS		421
#define ANA38407_HBM_MID_NITS		634
#define ANA38407_HBM_MAX_NITS		900
#define ANA38407_HBM_MIN_DBV		1282
#define ANA38407_HBM_MID_DBV		1623
#define ANA38407_HBM_MAX_DBV		2047
#define ANA38407_HBM_WATCHDOG_MS	60000
#define ANA38407_DIMMING_RESTORE_MS	50

/* Revision D; the downstream driver knows field ids 0x800003/0x800004. */
static const u8 ana38407_expected_id[3] = { 0x80, 0x00, 0x04 };

/*
 * On a cold boot the DDIC answers 00:00:00 and emits black, even though the
 * link is up and DRM reports the connector enabled; a suspend/resume then
 * recovers it and the id reads 80:00:04.  So the id is a reliable signal, and
 * the fault is not in this driver: replaying the init sequence, toggling reset
 * and even dropping the panel supplies the way unprepare/prepare does were all
 * measured to leave it at 00:00:00.  What differs on resume is that the DSI
 * host and PHY are re-initialised from scratch, rather than inherited from the
 * state the bootloader left behind after painting its logo.
 *
 * Log the mismatch so the cause is visible, but do not burn boot time cycling
 * the panel for a fix that does not work at this level.
 */

struct ana38407 {
	struct drm_panel panel;
	struct mipi_dsi_device *dsi;
	struct drm_dsc_config dsc;
	struct regulator_bulk_data *supplies;
	struct gpio_desc *reset_gpio;
	/* Serializes panel lifetime, normal brightness and optical FOD state. */
	struct mutex lock;
	struct delayed_work fod_watchdog;
	struct delayed_work hbm_watchdog;
	struct delayed_work dimming_restore;
	u16 user_brightness;
	u16 fod_brightness;
	u16 hbm_nits;
	u16 hbm_max_nits;
	unsigned int hbm_commit_phase;
	u8 vrr_fps;
	u8 acl_mode;
	bool prepared;
	bool enabled;
	bool boot_handover_done;
	bool fod_mode;
	bool fod_circle;
	bool cover_closed;
	struct work_struct cover_work;
	u8 id[3];
	char cell_id[23];
};

/*
 * gts9 panel rails (from the stock DTS): vddio 1.8 V (l12b), panel-ldo 1.8 V
 * (TLMM187 load switch), vdd 1.1 V (l11b), vci 3.0 V (l13b) and the AMOLED
 * ELVDD "avdd" ~5.5 V behind a GPIO load switch.  All five must be up before
 * the DDIC will light.
 */
static const struct regulator_bulk_data ana38407_supplies[] = {
	{ .supply = "vddio" },
	{ .supply = "panel-ldo" },
	{ .supply = "vdd" },
	{ .supply = "vci" },
	{ .supply = "avdd" },
};

static inline struct ana38407 *to_ana38407(struct drm_panel *panel)
{
	return container_of(panel, struct ana38407, panel);
}

/*
 * Samsung sequences these rails rather than raising them together: its
 * dsi_panel_pwr_supply brings up vddio first and then waits
 * qcom,supply-post-on-sleep = 0x14 (20 ms) before vdd and vci, with avdd - the
 * AMOLED ELVDD behind a load switch - after them.
 *
 * Enabling all four at once and sleeping afterwards, which is what a plain
 * regulator_bulk_enable() does, left the DDIC unreliable at every enable: a
 * cold boot came up black, a resume often needed two or three attempts, and
 * the first frames sometimes showed artefacts.
 */
static int ana38407_power_on(struct ana38407 *ctx)
{
	int ret;

	ret = regulator_enable(ctx->supplies[0].consumer);	/* vddio */
	if (ret)
		return ret;

	msleep(20);

	ret = regulator_bulk_enable(ARRAY_SIZE(ana38407_supplies) - 1,
				    &ctx->supplies[1]);		/* vdd, vci, avdd */
	if (ret)
		regulator_disable(ctx->supplies[0].consumer);

	return ret;
}

/* Pack a signed DSC range BPG offset into the 6-bit field. */
#define DSC_BPG_OFFSET(x)	((u8)((x) & DSC_RANGE_BPG_OFFSET_MASK))

static void ana38407_reset(struct ana38407 *ctx)
{
	/* Samsung reset-sequence <0 10 1 1>: assert low, release high. */
	gpiod_set_value_cansleep(ctx->reset_gpio, 1);
	usleep_range(5000, 6000);
	gpiod_set_value_cansleep(ctx->reset_gpio, 0);
	usleep_range(10000, 11000);
	gpiod_set_value_cansleep(ctx->reset_gpio, 1);
	usleep_range(10000, 11000);
}

/*
 * The optical sensor needs Samsung's short-lived fingerprint HBM sequence.
 * Keep every brightness and FOD transaction under the same lock: GNOME may
 * update the normal backlight while fprintd is sampling, but that new value
 * must only be remembered and restored after the sample has finished.
 */
static int ana38407_write_brightness_locked(struct ana38407 *ctx, u16 brightness)
{
	unsigned long mode_flags = ctx->dsi->mode_flags;
	int ret;

	ctx->dsi->mode_flags &= ~MIPI_DSI_MODE_LPM;
	ret = mipi_dsi_dcs_set_display_brightness_large(ctx->dsi, brightness);
	ctx->dsi->mode_flags = mode_flags;

	return ret;
}

static bool ana38407_is_dark(struct ana38407 *ctx)
{
	if (READ_ONCE(ctx->cover_closed))
		return true;
	if (ctx->panel.backlight && backlight_is_blank(ctx->panel.backlight))
		return true;
	return false;
}

static u16 ana38407_normal_nits_from_dbv(u16 dbv)
{
	if (dbv <= ANA38407_NORMAL_MIN_DBV)
		return ANA38407_NORMAL_MIN_NITS;
	if (dbv >= ANA38407_MAX_DBV)
		return ANA38407_NORMAL_MAX_NITS;

	return ANA38407_NORMAL_MIN_NITS +
	       DIV_ROUND_CLOSEST((u32)(dbv - ANA38407_NORMAL_MIN_DBV) *
				 (ANA38407_NORMAL_MAX_NITS - ANA38407_NORMAL_MIN_NITS),
				 ANA38407_MAX_DBV - ANA38407_NORMAL_MIN_DBV);
}

static u16 ana38407_hbm_dbv_from_nits(u16 nits)
{
	if (nits <= ANA38407_NORMAL_MAX_NITS)
		return ANA38407_HBM_MIN_DBV;
	if (nits >= ANA38407_HBM_MAX_NITS)
		return ANA38407_HBM_MAX_DBV;
	if (nits <= ANA38407_HBM_MID_NITS)
		return ANA38407_HBM_MIN_DBV +
		       DIV_ROUND_CLOSEST((u32)(nits - ANA38407_NORMAL_MAX_NITS) *
					 (ANA38407_HBM_MID_DBV - ANA38407_HBM_MIN_DBV),
					 ANA38407_HBM_MID_NITS - ANA38407_NORMAL_MAX_NITS);

	return ANA38407_HBM_MID_DBV +
	       DIV_ROUND_CLOSEST((u32)(nits - ANA38407_HBM_MID_NITS) *
				 (ANA38407_HBM_MAX_DBV - ANA38407_HBM_MID_DBV),
				 ANA38407_HBM_MAX_NITS - ANA38407_HBM_MID_NITS);
}

/*
 * Seamless 120HS / 60PHS refresh-rate switch from Samsung's GTS9 ANA38407
 * Revision-D (CtoZ) panel data: both modes share the 120HS link timing and
 * gamma LUT, avoiding modeset flicker or colour shift.
 */
static int ana38407_write_vrr_locked(struct ana38407 *ctx, u8 fps, bool lpm)
{
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };
	unsigned long mode_flags = ctx->dsi->mode_flags;
	u8 dd_div = (fps == 60) ? 0x01 : 0x00;

	if (lpm)
		ctx->dsi->mode_flags |= MIPI_DSI_MODE_LPM;
	else
		ctx->dsi->mode_flags &= ~MIPI_DSI_MODE_LPM;
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x60, 0x00);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x13, 0xdd);
	mipi_dsi_dcs_write_var_seq_multi(&dsi_ctx, 0xdd, dd_div);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x10, 0xb9);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb9, 0x80, 0x00, 0x00, 0x00);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0xa5, 0xa5);
	ctx->dsi->mode_flags = mode_flags;

	return dsi_ctx.accum_err;
}

/*
 * Automatic Current Limiter (ACL) from Samsung's GTS9 ANA38407 panel data:
 * 0 = off, 1 = 8%, 2 = 15%, 3 = 20% OLED power saving.
 */
static int ana38407_write_acl_locked(struct ana38407 *ctx, u8 mode, bool lpm)
{
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };
	unsigned long mode_flags = ctx->dsi->mode_flags;

	if (lpm)
		ctx->dsi->mode_flags |= MIPI_DSI_MODE_LPM;
	else
		ctx->dsi->mode_flags &= ~MIPI_DSI_MODE_LPM;
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_var_seq_multi(&dsi_ctx, 0x55, mode);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x5f, 0xc9);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc9, 0x00, 0x05);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x51, 0xc9);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc9, 0x40, 0xff, 0x26);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x62, 0xc9);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc9, 0x3e, 0x42);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	ctx->dsi->mode_flags = mode_flags;

	return dsi_ctx.accum_err;
}

static int ana38407_write_fod_locked(struct ana38407 *ctx, bool enable)
{
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };
	unsigned long mode_flags = ctx->dsi->mode_flags;
	bool dark = ana38407_is_dark(ctx);
	u8 brightness_hi = dark ? 0 : ctx->user_brightness >> 8;
	u8 brightness_lo = dark ? 0 : ctx->user_brightness & 0xff;

	/* The folio cover must stay dark even if AOD/FOD is requested. */
	if (enable && dark)
		return -EBUSY;

	/* Send in HS mode so DCS 0x53/0x51 latches on the immediate frame. */
	ctx->dsi->mode_flags &= ~MIPI_DSI_MODE_LPM;
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	if (enable) {
		u16 fod_dbv = ctx->fod_brightness;
		u8 fod_hi = fod_dbv >> 8;
		u8 fod_lo = fod_dbv & 0xff;
		bool already_at_fod_hbm = !ctx->fod_mode && ctx->hbm_nits &&
			ana38407_hbm_dbv_from_nits(ctx->hbm_nits) == fod_dbv;

		cancel_delayed_work(&ctx->dimming_restore);
		/* Ensure ACL does not dim the optical fingerprint light spot. */
		if (ctx->acl_mode)
			mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x55, 0x00);
		/* Revision-D optical FOD + FlatZ sequence from Samsung's panel data. */
		if (!already_at_fod_hbm) {
			mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x53, 0xe0);
			mipi_dsi_dcs_write_var_seq_multi(&dsi_ctx, 0x51,
							 fod_hi, fod_lo);
		}
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x0a, 0xe0);
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xe0, 0x3c, 0xfd, 0xff,
					     0x15, 0x00, 0x00, 0x66, 0xcc,
					     0x00, 0xff, 0x12);
	} else if (ctx->hbm_nits && !dark) {
		/* Restore active HDR/EDR HBM instead of dropping to SDR. */
		u16 dbv = ana38407_hbm_dbv_from_nits(ctx->hbm_nits);
		u8 dbv_hi = dbv >> 8;
		u8 dbv_lo = dbv & 0xff;

		cancel_delayed_work(&ctx->dimming_restore);
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x53, 0xe0);
		mipi_dsi_dcs_write_var_seq_multi(&dsi_ctx, 0x51,
						 dbv_hi, dbv_lo);
	} else {
		/*
		 * Use DD=0 (0x53 0x20) for an instant single-frame handoff back
		 * to SDR, then re-enable smooth hardware dimming (0x53 0x28)
		 * once settled so normal brightness slider drags stay smooth.
		 */
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x53, 0x20);
		mipi_dsi_dcs_write_var_seq_multi(&dsi_ctx, 0x51,
						 brightness_hi, brightness_lo);
		mod_delayed_work(system_dfl_wq, &ctx->dimming_restore,
				 msecs_to_jiffies(ANA38407_DIMMING_RESTORE_MS));
	}
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	ctx->dsi->mode_flags = mode_flags;

	if (!enable && ctx->acl_mode && !dsi_ctx.accum_err)
		ana38407_write_acl_locked(ctx, ctx->acl_mode, false);

	return dsi_ctx.accum_err;
}

static int ana38407_generic_write(struct ana38407 *ctx, const u8 *data,
				  size_t len)
{
	ssize_t ret;

	ret = mipi_dsi_generic_write(ctx->dsi, data, len);
	if (ret < 0)
		return ret;

	return 0;
}

static int ana38407_write_fod_circle_locked(struct ana38407 *ctx, bool enable)
{
	static const u8 level2_unlock[] = { 0xf1, 0x5a, 0x5a };
	static const u8 level2_lock[] = { 0xf1, 0xa5, 0xa5 };
	u8 circle[] = { 0x7a, 0x05, 0x00, 0x00, enable ? 0x00 : 0x02 };
	unsigned long mode_flags = ctx->dsi->mode_flags;
	int ret, lock_ret;

	/* The folio cover must stay dark even if AOD/FOD is requested. */
	if (enable && ana38407_is_dark(ctx))
		return -EBUSY;

	ctx->dsi->mode_flags |= MIPI_DSI_MODE_LPM;
	ret = ana38407_generic_write(ctx, level2_unlock,
				     sizeof(level2_unlock));
	if (!ret)
		ret = ana38407_generic_write(ctx, circle, sizeof(circle));
	lock_ret = ana38407_generic_write(ctx, level2_lock,
					  sizeof(level2_lock));
	ctx->dsi->mode_flags = mode_flags;
	if (!ret)
		ret = lock_ret;

	/* No TE-wait primitive is available here; cover two frames at 60 Hz. */
	if (!ret)
		msleep(ANA38407_FOD_SETTLE_MS);

	return ret;
}

static int ana38407_fod_cleanup_locked(struct ana38407 *ctx)
{
	int ret = 0, tmp;

	if (ctx->fod_circle) {
		tmp = ana38407_write_fod_circle_locked(ctx, false);
		if (!ret)
			ret = tmp;
		ctx->fod_circle = false;
	}

	if (ctx->fod_mode) {
		tmp = ana38407_write_fod_locked(ctx, false);
		if (!ret)
			ret = tmp;
		ctx->fod_mode = false;
		if (ctx->hbm_nits && !ana38407_is_dark(ctx))
			mod_delayed_work(system_dfl_wq, &ctx->hbm_watchdog,
					 msecs_to_jiffies(ANA38407_HBM_WATCHDOG_MS));
	}

	return ret;
}

static void ana38407_fod_watchdog_work(struct work_struct *work)
{
	struct ana38407 *ctx = container_of(to_delayed_work(work),
						  struct ana38407,
						  fod_watchdog);
	int ret = 0;

	mutex_lock(&ctx->lock);
	if (ctx->prepared && ctx->enabled) {
		ret = ana38407_fod_cleanup_locked(ctx);
	} else {
		ctx->fod_circle = false;
		ctx->fod_mode = false;
	}
	mutex_unlock(&ctx->lock);

	if (ret)
		dev_warn(&ctx->dsi->dev,
			 "failed to leave fingerprint display mode: %d\n", ret);
}

static void ana38407_dimming_restore_work(struct work_struct *work)
{
	struct ana38407 *ctx = container_of(to_delayed_work(work),
					    struct ana38407,
					    dimming_restore);
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };
	unsigned long mode_flags;

	mutex_lock(&ctx->lock);
	if (ctx->prepared && ctx->enabled && !ctx->fod_mode && !ctx->hbm_nits) {
		mode_flags = ctx->dsi->mode_flags;
		ctx->dsi->mode_flags &= ~MIPI_DSI_MODE_LPM;
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x53, 0x28);
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
		ctx->dsi->mode_flags = mode_flags;
	}
	mutex_unlock(&ctx->lock);
}

static int ana38407_write_hbm_locked(struct ana38407 *ctx, u16 nits)
{
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };
	unsigned long mode_flags = ctx->dsi->mode_flags;
	bool dark = ana38407_is_dark(ctx);
	u16 dbv;
	u8 dbv_hi, dbv_lo;

	if (nits && dark)
		return -EBUSY;

	/* Send in HS mode so DCS 0x53/0x51 latches on the atomic commit frame. */
	ctx->dsi->mode_flags &= ~MIPI_DSI_MODE_LPM;
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	if (nits) {
		cancel_delayed_work(&ctx->dimming_restore);
		dbv = ana38407_hbm_dbv_from_nits(nits);
		dbv_hi = dbv >> 8;
		dbv_lo = dbv & 0xff;
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x53, 0xe0);
		mipi_dsi_dcs_write_var_seq_multi(&dsi_ctx, 0x51,
						 dbv_hi, dbv_lo);
	} else {
		dbv = dark ? 0 : ctx->user_brightness;
		dbv_hi = dbv >> 8;
		dbv_lo = dbv & 0xff;
		/* Instant DD=0 exit to match compositor frame flip; restore DD=1 later. */
		mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x53, 0x20);
		mipi_dsi_dcs_write_var_seq_multi(&dsi_ctx, 0x51,
						 dbv_hi, dbv_lo);
		mod_delayed_work(system_dfl_wq, &ctx->dimming_restore,
				 msecs_to_jiffies(ANA38407_DIMMING_RESTORE_MS));
	}
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	ctx->dsi->mode_flags = mode_flags;

	return dsi_ctx.accum_err;
}

static int ana38407_hbm_cleanup_locked(struct ana38407 *ctx)
{
	int ret = 0;

	cancel_delayed_work(&ctx->hbm_watchdog);
	if (ctx->hbm_nits) {
		if (ctx->prepared && !ctx->fod_mode)
			ret = ana38407_write_hbm_locked(ctx, 0);
		ctx->hbm_nits = 0;
	}

	return ret;
}

static void ana38407_hbm_watchdog_work(struct work_struct *work)
{
	struct ana38407 *ctx = container_of(to_delayed_work(work),
						  struct ana38407,
						  hbm_watchdog);
	int ret = 0;

	mutex_lock(&ctx->lock);
	if (ctx->hbm_nits) {
		if (ctx->prepared && ctx->enabled && !ctx->fod_mode)
			ret = ana38407_write_hbm_locked(ctx, 0);
		ctx->hbm_nits = 0;
	}
	mutex_unlock(&ctx->lock);

	if (ret)
		dev_warn(&ctx->dsi->dev,
			 "failed to leave HBM on watchdog expiry: %d\n", ret);
}

/*
 * Power-on DCS sequence, transcribed from the panel PDF (macros expanded).
 * Level keys 0xF0/0xF1 0x5A 0x5A unlock; 0xA5 0xA5 relock.  The 0xC0/0xB0/0xC1
 * triples are indirect DDIC register accesses (Samsung "gpara").
 */
static int ana38407_on(struct ana38407 *ctx)
{
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };
	struct drm_dsc_picture_parameter_set pps;
	u8 module_info[11] = { };
	u8 id[3] = {};
	u16 brightness;
	ssize_t module_info_len;

	/* Resume or modeset with the cover closed / bl_power blanked must stay dark. */
	brightness = ana38407_is_dark(ctx) ? 0 : ctx->user_brightness;

	ctx->dsi->mode_flags |= MIPI_DSI_MODE_LPM;

	/*
	 * POWER_ON_PRE_SETTING order: the slew-boosting-off and display-on-delay
	 * register writes come BEFORE sleep-out.  The panel id (0x80 0x00 0x04)
	 * is revision D, so the rev-B SSCG programming does not apply.
	 */

	/* SLEW_BOOSTING_OFF */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x2a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x13, 0x4f, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x2a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x13, 0x62, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x2a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x13, 0x75, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x2a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x13, 0x88, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0xa5, 0xa5);

	/* PM_EN_DISP_ON_DELAY */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x00);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x14, 0x35, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x23);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x01, 0x04, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0xa5, 0xa5);

	/* sleep out */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x11);
	mipi_dsi_msleep(&dsi_ctx, 120);

	/*
	 * Confirm the DDIC answers on the DSI link.  Kept here, right after
	 * sleep-out, because that is where it reliably responds; prepare()
	 * checks the result and retries the whole sequence if it is wrong.
	 */
	mipi_dsi_dcs_read(ctx->dsi, 0xda, &id[0], 1);
	mipi_dsi_dcs_read(ctx->dsi, 0xdb, &id[1], 1);
	mipi_dsi_dcs_read(ctx->dsi, 0xdc, &id[2], 1);
	memcpy(ctx->id, id, sizeof(ctx->id));
	dev_info(&ctx->dsi->dev, "ana38407 panel id: %02x %02x %02x\n",
		 id[0], id[1], id[2]);

	/*
	 * Samsung's fingerprint TA binds optical calibration to the panel cell ID.
	 * RX_MODULE_INFO is DCS A1, 11 bytes under the level-0 key; Android exposes
	 * bytes 4..10 followed by 0..3 as 22 lowercase hexadecimal characters.
	 */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	module_info_len = mipi_dsi_dcs_read(ctx->dsi, 0xa1, module_info,
					    sizeof(module_info));
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	if (module_info_len == (ssize_t)sizeof(module_info)) {
		snprintf(ctx->cell_id, sizeof(ctx->cell_id),
			 "%02x%02x%02x%02x%02x%02x%02x%02x%02x%02x%02x",
			 module_info[4], module_info[5], module_info[6],
			 module_info[7], module_info[8], module_info[9],
			 module_info[10], module_info[0], module_info[1],
			 module_info[2], module_info[3]);
		dev_info(&ctx->dsi->dev, "ana38407 cell id: %s\n", ctx->cell_id);
	} else {
		ctx->cell_id[0] = '\0';
		dev_warn(&ctx->dsi->dev,
			 "failed to read panel cell id: %zd\n", module_info_len);
	}

	/* MX_IP_ENABLE */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x23);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x09, 0xb2, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0xa5, 0xa5);

	/* TCON_INTR_SETTING (TE active low) */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x02);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x14, 0x46, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x13);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x08, 0xcf, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x05);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x09, 0xcd, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0xa5, 0xa5);

	/* TE_ON */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x35, 0x00);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);

	/* TSP_SYNC_SETTING (rev C+) */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x0b, 0xb9);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb9, 0xcc);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);

	/*
	 * DSC: enable compression and send the Picture Parameter Set as a proper
	 * MIPI PPS packet generated from drm_dsc_config (this is how mainline
	 * command-mode DSC panels do it; a hand-rolled DCS 0x0A long write is the
	 * wrong packet type).
	 */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_compression_mode_multi(&dsi_ctx, true);
	drm_dsc_pps_payload_pack(&pps, &ctx->dsc);
	mipi_dsi_picture_parameter_set_multi(&dsi_ctx, &pps);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);

	/* DIA_SETTING (digital image adjust on) */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x91, 0x02);

	/*
	 * BRIGHTNESS: dimming control (normal) + an explicit non-zero brightness
	 * level (0x51, 12-bit).  Without a real 0x51 write the DDIC emits black
	 * even with the display on.  The level is the desktop's current value
	 * (0x7ff at first light), so a resume does not flash to full brightness.
	 */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0x53, 0x28);
	mipi_dsi_dcs_write_var_seq_multi(&dsi_ctx, 0x51,
					 brightness >> 8,
					 brightness & 0xff);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);

	/* SP_SETTING */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc3, 0x02);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);

	mipi_dsi_msleep(&dsi_ctx, 20);

	/* SLEW_BOOSTING_ON */
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0x5a, 0x5a);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x2e);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x13, 0x4f, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x2e);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x13, 0x62, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x2e);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x13, 0x75, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc1, 0x2e);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xb0, 0x03);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x13, 0x88, 0x81);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf1, 0xa5, 0xa5);

	/*
	 * The stock panel declares samsung,delayed-display-on: complete the
	 * initialisation here, but keep the OLED dark until the bridge's enable
	 * phase, when the DPU/DSI command-mode stream is ready.  Sending 0x29
	 * from prepare exposed unsynchronised DSC data after resume: the shell's
	 * freshly damaged top bar was valid while the rest of the panel GRAM
	 * contained coloured noise.
	 */
	mipi_dsi_msleep(&dsi_ctx, 100);

	return dsi_ctx.accum_err;
}

static int ana38407_enable(struct drm_panel *panel)
{
	struct ana38407 *ctx = to_ana38407(panel);
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };
	int ret = 0;

	mutex_lock(&ctx->lock);
	if (!ctx->prepared) {
		ret = -EPIPE;
		goto out_unlock;
	}
	if (ctx->enabled)
		goto out_unlock;

	ctx->dsi->mode_flags |= MIPI_DSI_MODE_LPM;
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0x5a, 0x5a);
	mipi_dsi_dcs_set_display_on_multi(&dsi_ctx);
	mipi_dsi_dcs_write_seq_multi(&dsi_ctx, 0xf0, 0xa5, 0xa5);
	mipi_dsi_msleep(&dsi_ctx, 20);
	ret = dsi_ctx.accum_err;
	if (!ret) {
		ctx->enabled = true;
		/*
		 * Restore non-default VRR / ACL in LPM after display-on so
		 * default boot stays byte-identical to stock init and a failed
		 * VRR/ACL write can never block panel bring-up.
		 */
		if (ctx->vrr_fps != 120) {
			int vrr_ret = ana38407_write_vrr_locked(ctx, ctx->vrr_fps, true);

			if (vrr_ret)
				dev_warn(&ctx->dsi->dev,
					 "failed to restore vrr_fps=%u: %d\n",
					 ctx->vrr_fps, vrr_ret);
		}
		if (ctx->acl_mode) {
			int acl_ret = ana38407_write_acl_locked(ctx, ctx->acl_mode, true);

			if (acl_ret)
				dev_warn(&ctx->dsi->dev,
					 "failed to restore acl_mode=%u: %d\n",
					 ctx->acl_mode, acl_ret);
		}
	}

out_unlock:
	mutex_unlock(&ctx->lock);
	return ret;
}

static int ana38407_disable(struct drm_panel *panel)
{
	struct ana38407 *ctx = to_ana38407(panel);
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };
	int cleanup_ret = 0, ret = 0;

	mutex_lock(&ctx->lock);
	if (!ctx->enabled)
		goto out_unlock;

	cleanup_ret = ana38407_fod_cleanup_locked(ctx);
	if (!cleanup_ret)
		cleanup_ret = ana38407_hbm_cleanup_locked(ctx);
	else
		ana38407_hbm_cleanup_locked(ctx);
	ctx->dsi->mode_flags |= MIPI_DSI_MODE_LPM;
	mipi_dsi_dcs_set_display_off_multi(&dsi_ctx);
	mipi_dsi_msleep(&dsi_ctx, 20);
	ret = dsi_ctx.accum_err;
	ctx->enabled = false;

out_unlock:
	mutex_unlock(&ctx->lock);
	cancel_delayed_work_sync(&ctx->fod_watchdog);
	cancel_delayed_work_sync(&ctx->hbm_watchdog);
	cancel_delayed_work_sync(&ctx->dimming_restore);

	return ret ?: cleanup_ret;
}

static int ana38407_sleep_in(struct ana38407 *ctx)
{
	struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };

	ctx->dsi->mode_flags |= MIPI_DSI_MODE_LPM;
	mipi_dsi_dcs_enter_sleep_mode_multi(&dsi_ctx);
	mipi_dsi_msleep(&dsi_ctx, 120);

	return dsi_ctx.accum_err;
}

static int ana38407_prepare(struct drm_panel *panel)
{
	struct ana38407 *ctx = to_ana38407(panel);
	int ret;

	mutex_lock(&ctx->lock);
	if (ctx->prepared) {
		ret = 0;
		goto out_unlock;
	}

	ret = ana38407_power_on(ctx);
	if (ret)
		goto out_unlock;

	if (!ctx->boot_handover_done) {
		struct mipi_dsi_multi_context dsi_ctx = { .dsi = ctx->dsi };

		/*
		 * Samsung ABL hands off the panel actively emitting (0x29 ON,
		 * ELVDD live).  Send best-effort Display OFF + Sleep IN before
		 * asserting reset_gpio low so the AMOLED matrix discharges
		 * cleanly instead of hot-resetting into a white/green flash.
		 */
		ctx->dsi->mode_flags |= MIPI_DSI_MODE_LPM;
		mipi_dsi_dcs_set_display_off_multi(&dsi_ctx);
		mipi_dsi_msleep(&dsi_ctx, 20);
		mipi_dsi_dcs_enter_sleep_mode_multi(&dsi_ctx);
		mipi_dsi_msleep(&dsi_ctx, 120);
		ctx->boot_handover_done = true;
	}

	ana38407_reset(ctx);

	ret = ana38407_on(ctx);
	if (ret) {
		gpiod_set_value_cansleep(ctx->reset_gpio, 0);
		regulator_bulk_disable(ARRAY_SIZE(ana38407_supplies), ctx->supplies);
		goto out_unlock;
	}
	ctx->prepared = true;

	if (memcmp(ctx->id, ana38407_expected_id, sizeof(ctx->id)))
		dev_warn(&ctx->dsi->dev,
			 "panel id %02x %02x %02x, expected %02x %02x %02x: the panel will stay dark until a suspend/resume re-initialises the DSI host\n",
			 ctx->id[0], ctx->id[1], ctx->id[2],
			 ana38407_expected_id[0], ana38407_expected_id[1],
			 ana38407_expected_id[2]);

out_unlock:
	mutex_unlock(&ctx->lock);
	return ret;
}

static int ana38407_unprepare(struct drm_panel *panel)
{
	struct ana38407 *ctx = to_ana38407(panel);
	int cleanup_ret = 0, ret = 0;

	mutex_lock(&ctx->lock);
	if (!ctx->prepared)
		goto out_unlock;

	cleanup_ret = ana38407_fod_cleanup_locked(ctx);
	if (ctx->hbm_nits) {
		int hbm_ret = ana38407_hbm_cleanup_locked(ctx);

		if (!cleanup_ret)
			cleanup_ret = hbm_ret;
	}
	ret = ana38407_sleep_in(ctx);
	ctx->enabled = false;
	ctx->prepared = false;
	gpiod_set_value_cansleep(ctx->reset_gpio, 0);
	regulator_bulk_disable(ARRAY_SIZE(ana38407_supplies), ctx->supplies);

out_unlock:
	mutex_unlock(&ctx->lock);
	cancel_delayed_work_sync(&ctx->fod_watchdog);
	cancel_delayed_work_sync(&ctx->hbm_watchdog);
	cancel_delayed_work_sync(&ctx->dimming_restore);

	return ret ?: cleanup_ret;
}

/* All three timing modes from the stock DTBO, hactive/vactive 2560x1600. */
static const struct drm_display_mode ana38407_modes[] = {
	{	/* 120 Hz */
		.clock = (2560 + 34 + 64 + 34) * (1600 + 42 + 64 + 32) * 120 / 1000,
		.hdisplay = 2560, .hsync_start = 2560 + 34, .hsync_end = 2560 + 34 + 64,
		.htotal = 2560 + 34 + 64 + 34,
		.vdisplay = 1600, .vsync_start = 1600 + 42, .vsync_end = 1600 + 42 + 64,
		.vtotal = 1600 + 42 + 64 + 32,
	},
	{	/* 60 Hz */
		.clock = (2560 + 128 + 512 + 203) * (1600 + 127 + 512 + 257) * 60 / 1000,
		.hdisplay = 2560, .hsync_start = 2560 + 128, .hsync_end = 2560 + 128 + 512,
		.htotal = 2560 + 128 + 512 + 203,
		.vdisplay = 1600, .vsync_start = 1600 + 127, .vsync_end = 1600 + 127 + 512,
		.vtotal = 1600 + 127 + 512 + 257,
	},
	{	/* 30 Hz */
		.clock = (2560 + 600 + 735 + 512) * (1600 + 512 + 512 + 512) * 30 / 1000,
		.hdisplay = 2560, .hsync_start = 2560 + 600, .hsync_end = 2560 + 600 + 735,
		.htotal = 2560 + 600 + 735 + 512,
		.vdisplay = 1600, .vsync_start = 1600 + 512, .vsync_end = 1600 + 512 + 512,
		.vtotal = 1600 + 512 + 512 + 512,
	},
};

static int ana38407_get_modes(struct drm_panel *panel,
			      struct drm_connector *connector)
{
	struct drm_display_mode *mode;
	int i, count = 0;

	for (i = 0; i < ARRAY_SIZE(ana38407_modes); i++) {
		mode = drm_mode_duplicate(connector->dev, &ana38407_modes[i]);
		if (!mode)
			continue;
		mode->type = DRM_MODE_TYPE_DRIVER;
		if (i == 0)
			mode->type |= DRM_MODE_TYPE_PREFERRED;
		mode->width_mm = 236;
		mode->height_mm = 148;
		drm_mode_set_name(mode);
		drm_mode_probed_add(connector, mode);
		count++;
	}

	connector->display_info.width_mm = 236;
	connector->display_info.height_mm = 148;
	connector->display_info.bpc = 8;

	return count;
}

static const struct drm_panel_funcs ana38407_panel_funcs = {
	.prepare = ana38407_prepare,
	.enable = ana38407_enable,
	.disable = ana38407_disable,
	.unprepare = ana38407_unprepare,
	.get_modes = ana38407_get_modes,
};

/*
 * The backlight class keeps the DDIC's 0..2047 range so saved desktop values
 * and other consumers see the same scale as before; the slider value is a
 * position, so translate it to the stock 0..255 platform level first.
 */
static u16 ana38407_dbv_from_raw(unsigned int raw)
{
	unsigned int level = DIV_ROUND_CLOSEST(raw * (ANA38407_BL_LEVELS - 1),
					       ANA38407_MAX_DBV);

	level = min_t(unsigned int, level, ANA38407_BL_LEVELS - 1);
	return ana38407_normal_dbv[level];
}

static int ana38407_bl_update(struct backlight_device *bl)
{
	struct ana38407 *ctx = bl_get_data(bl);
	bool dark = READ_ONCE(ctx->cover_closed) || backlight_is_blank(bl);
	unsigned int raw = min_t(unsigned int, bl->props.brightness,
				 ANA38407_MAX_DBV);
	u16 dbv = ana38407_dbv_from_raw(raw);
	int ret = 0;

	mutex_lock(&ctx->lock);
	/* Keep the user's brightness for the next open/unblank, but emit black now. */
	if (dark) {
		ana38407_hbm_cleanup_locked(ctx);
	} else {
		ctx->user_brightness = dbv;
	}
	if (ctx->prepared && !ctx->fod_mode && !ctx->hbm_nits)
		ret = ana38407_write_brightness_locked(ctx, dark ? 0 : dbv);
	mutex_unlock(&ctx->lock);

	return ret;
}

static const struct backlight_ops ana38407_bl_ops = {
	.update_status = ana38407_bl_update,
};

static struct ana38407 *ana38407_from_bl_dev(struct device *dev)
{
	return bl_get_data(to_backlight_device(dev));
}

static void ana38407_update_fod_watchdog_locked(struct ana38407 *ctx)
{
	if (ctx->fod_mode || ctx->fod_circle)
		mod_delayed_work(system_dfl_wq, &ctx->fod_watchdog,
				 msecs_to_jiffies(ANA38407_FOD_WATCHDOG_MS));
	else
		cancel_delayed_work(&ctx->fod_watchdog);
}

static ssize_t fod_mode_show(struct device *dev,
			     struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	bool enabled;

	mutex_lock(&ctx->lock);
	enabled = ctx->fod_mode;
	mutex_unlock(&ctx->lock);

	return sysfs_emit(buf, "%u\n", enabled);
}

static ssize_t fod_mode_store(struct device *dev,
			      struct device_attribute *attr,
			      const char *buf, size_t count)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	bool enable;
	int ret;

	ret = kstrtobool(buf, &enable);
	if (ret)
		return ret;

	mutex_lock(&ctx->lock);
	if (!ctx->prepared || !ctx->enabled) {
		ret = -EPIPE;
		goto out_unlock;
	}

	if (ctx->fod_mode == enable) {
		ana38407_update_fod_watchdog_locked(ctx);
		ret = 0;
		goto out_unlock;
	}

	if (enable) {
		/* Preserve ctx->hbm_nits so exiting FOD restores active HDR HBM. */
		ret = ana38407_write_fod_locked(ctx, true);
		if (ret) {
			/* A failed sequence may have raised HBM; restore prior mode. */
			ana38407_write_fod_locked(ctx, false);
			goto out_unlock;
		}
		ctx->fod_mode = true;
	} else {
		ret = ana38407_fod_cleanup_locked(ctx);
	}
	ana38407_update_fod_watchdog_locked(ctx);

out_unlock:
	mutex_unlock(&ctx->lock);
	return ret ? ret : count;
}

static ssize_t fod_circle_show(struct device *dev,
			       struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	bool enabled;

	mutex_lock(&ctx->lock);
	enabled = ctx->fod_circle;
	mutex_unlock(&ctx->lock);

	return sysfs_emit(buf, "%u\n", enabled);
}

static ssize_t fod_circle_store(struct device *dev,
				struct device_attribute *attr,
				const char *buf, size_t count)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	bool enable;
	int ret;

	ret = kstrtobool(buf, &enable);
	if (ret)
		return ret;

	mutex_lock(&ctx->lock);
	if (!ctx->prepared || !ctx->enabled) {
		ret = -EPIPE;
		goto out_unlock;
	}
	if (enable && !ctx->fod_mode) {
		ret = -EINVAL;
		goto out_unlock;
	}
	if (ctx->fod_circle == enable) {
		ana38407_update_fod_watchdog_locked(ctx);
		ret = 0;
		goto out_unlock;
	}

	ret = ana38407_write_fod_circle_locked(ctx, enable);
	if (!ret)
		ctx->fod_circle = enable;
	else if (enable)
		ana38407_write_fod_circle_locked(ctx, false);
	ana38407_update_fod_watchdog_locked(ctx);

out_unlock:
	mutex_unlock(&ctx->lock);
	return ret ? ret : count;
}

static ssize_t fod_ready_show(struct device *dev,
			      struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	bool ready;

	mutex_lock(&ctx->lock);
	ready = ctx->prepared && ctx->enabled;
	mutex_unlock(&ctx->lock);

	return sysfs_emit(buf, "%u\n", ready);
}

static ssize_t fod_brightness_show(struct device *dev,
				   struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	u16 dbv;

	mutex_lock(&ctx->lock);
	dbv = ctx->fod_brightness;
	mutex_unlock(&ctx->lock);

	/* Raw WRDISBV programmed by fod_mode, not the desktop's saved value. */
	return sysfs_emit(buf, "%u\n", dbv);
}

static ssize_t fod_brightness_store(struct device *dev,
				    struct device_attribute *attr,
				    const char *buf, size_t count)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	unsigned int dbv;
	int ret;

	ret = kstrtouint(buf, 0, &dbv);
	if (ret)
		return ret;
	if (dbv < ANA38407_HBM_MIN_DBV || dbv > ANA38407_HBM_MAX_DBV)
		return -EINVAL;

	mutex_lock(&ctx->lock);
	ctx->fod_brightness = dbv;
	if (ctx->fod_mode && ctx->prepared && ctx->enabled)
		ret = ana38407_write_fod_locked(ctx, true);
	mutex_unlock(&ctx->lock);

	return ret ? ret : count;
}

static ssize_t cell_id_show(struct device *dev,
			    struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	ssize_t ret;

	mutex_lock(&ctx->lock);
	ret = ctx->cell_id[0] ? sysfs_emit(buf, "%s\n", ctx->cell_id) : -ENODATA;
	mutex_unlock(&ctx->lock);

	return ret;
}

static ssize_t hbm_nits_show(struct device *dev,
			     struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	u16 nits;

	mutex_lock(&ctx->lock);
	nits = ctx->hbm_nits;
	mutex_unlock(&ctx->lock);

	return sysfs_emit(buf, "%u\n", nits);
}

static ssize_t hbm_nits_store(struct device *dev,
			      struct device_attribute *attr,
			      const char *buf, size_t count)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	unsigned int req;
	int ret;

	ret = kstrtouint(buf, 0, &req);
	if (ret)
		return ret;
	if (req != 0 &&
	    (req < ANA38407_HBM_MIN_NITS || req > ANA38407_HBM_MAX_NITS))
		return -EINVAL;

	mutex_lock(&ctx->lock);
	if (!ctx->prepared || !ctx->enabled) {
		ret = -EPIPE;
		goto out_unlock;
	}
	if (ctx->fod_mode) {
		/* Record HDR HBM lease updates while FOD owns the DDIC. */
		if (req == 0) {
			cancel_delayed_work(&ctx->hbm_watchdog);
			ctx->hbm_nits = 0;
			ret = 0;
		} else if (ctx->hbm_max_nits < ANA38407_HBM_MIN_NITS) {
			cancel_delayed_work(&ctx->hbm_watchdog);
			ctx->hbm_nits = 0;
			ret = -EBUSY;
		} else {
			ctx->hbm_nits = min_t(unsigned int, req,
					      ctx->hbm_max_nits);
			mod_delayed_work(system_dfl_wq, &ctx->hbm_watchdog,
					 msecs_to_jiffies(ANA38407_HBM_WATCHDOG_MS));
			ret = 0;
		}
		goto out_unlock;
	}

	if (req == 0) {
		ret = ana38407_hbm_cleanup_locked(ctx);
		goto out_unlock;
	}

	if (ctx->hbm_max_nits < ANA38407_HBM_MIN_NITS) {
		ana38407_hbm_cleanup_locked(ctx);
		ret = -EBUSY;
		goto out_unlock;
	}

	req = min_t(unsigned int, req, ctx->hbm_max_nits);
	if (ctx->hbm_nits != req) {
		ret = ana38407_write_hbm_locked(ctx, req);
		if (ret) {
			ana38407_write_hbm_locked(ctx, 0);
			ctx->hbm_nits = 0;
			cancel_delayed_work(&ctx->hbm_watchdog);
			goto out_unlock;
		}
		ctx->hbm_nits = req;
	}
	mod_delayed_work(system_dfl_wq, &ctx->hbm_watchdog,
			 msecs_to_jiffies(ANA38407_HBM_WATCHDOG_MS));
	ret = 0;

out_unlock:
	mutex_unlock(&ctx->lock);
	return ret ? ret : count;
}

static ssize_t hbm_max_nits_show(struct device *dev,
				 struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	u16 max_nits;

	mutex_lock(&ctx->lock);
	max_nits = ctx->hbm_max_nits;
	mutex_unlock(&ctx->lock);

	return sysfs_emit(buf, "%u\n", max_nits);
}

static ssize_t hbm_max_nits_store(struct device *dev,
				  struct device_attribute *attr,
				  const char *buf, size_t count)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	unsigned int ceiling;
	int ret = 0;

	ret = kstrtouint(buf, 0, &ceiling);
	if (ret)
		return ret;
	if (ceiling != 0 &&
	    (ceiling < ANA38407_HBM_MIN_NITS || ceiling > ANA38407_HBM_MAX_NITS))
		return -EINVAL;

	mutex_lock(&ctx->lock);
	ctx->hbm_max_nits = ceiling;
	if (ctx->hbm_nits > ceiling) {
		if (ceiling < ANA38407_HBM_MIN_NITS) {
			ret = ana38407_hbm_cleanup_locked(ctx);
		} else if (ctx->prepared && ctx->enabled && !ctx->fod_mode) {
			ret = ana38407_write_hbm_locked(ctx, ceiling);
			if (!ret)
				ctx->hbm_nits = ceiling;
		} else if (ctx->fod_mode) {
			ctx->hbm_nits = ceiling;
		} else {
			ctx->hbm_nits = 0;
			cancel_delayed_work(&ctx->hbm_watchdog);
		}
	}
	mutex_unlock(&ctx->lock);

	return ret ? ret : count;
}

static ssize_t current_nits_show(struct device *dev,
				 struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	u16 nits;

	mutex_lock(&ctx->lock);
	nits = ana38407_normal_nits_from_dbv(ctx->user_brightness);
	mutex_unlock(&ctx->lock);

	return sysfs_emit(buf, "%u\n", nits);
}

static ssize_t hbm_commit_phase_show(struct device *dev,
				     struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	unsigned int phase = READ_ONCE(ctx->hbm_commit_phase);

	return sysfs_emit(buf, "%u\n", phase);
}

static ssize_t hbm_commit_phase_store(struct device *dev,
				      struct device_attribute *attr,
				      const char *buf, size_t count)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	unsigned int phase;
	int ret;

	ret = kstrtouint(buf, 0, &phase);
	if (ret)
		return ret;
	if (phase > 1)
		return -EINVAL;

	WRITE_ONCE(ctx->hbm_commit_phase, phase);
	return count;
}

static ssize_t vrr_fps_show(struct device *dev,
			    struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	u8 fps;

	mutex_lock(&ctx->lock);
	fps = ctx->vrr_fps;
	mutex_unlock(&ctx->lock);

	return sysfs_emit(buf, "%u\n", fps);
}

static ssize_t vrr_fps_store(struct device *dev,
			     struct device_attribute *attr,
			     const char *buf, size_t count)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	unsigned int fps;
	int ret = 0;

	ret = kstrtouint(buf, 0, &fps);
	if (ret)
		return ret;
	if (fps != 60 && fps != 120)
		return -EINVAL;

	mutex_lock(&ctx->lock);
	if (ctx->vrr_fps != fps) {
		if (ctx->prepared && ctx->enabled)
			ret = ana38407_write_vrr_locked(ctx, fps, false);
		if (!ret)
			ctx->vrr_fps = fps;
	}
	mutex_unlock(&ctx->lock);

	return ret ? ret : count;
}

static ssize_t acl_mode_show(struct device *dev,
			     struct device_attribute *attr, char *buf)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	u8 mode;

	mutex_lock(&ctx->lock);
	mode = ctx->acl_mode;
	mutex_unlock(&ctx->lock);

	return sysfs_emit(buf, "%u\n", mode);
}

static ssize_t acl_mode_store(struct device *dev,
			      struct device_attribute *attr,
			      const char *buf, size_t count)
{
	struct ana38407 *ctx = ana38407_from_bl_dev(dev);
	unsigned int mode;
	int ret = 0;

	ret = kstrtouint(buf, 0, &mode);
	if (ret)
		return ret;
	if (mode > 3)
		return -EINVAL;

	mutex_lock(&ctx->lock);
	if (ctx->acl_mode != mode) {
		if (ctx->prepared && ctx->enabled && !ctx->fod_mode)
			ret = ana38407_write_acl_locked(ctx, mode, false);
		if (!ret)
			ctx->acl_mode = mode;
	}
	mutex_unlock(&ctx->lock);

	return ret ? ret : count;
}

static DEVICE_ATTR_RW(fod_mode);
static DEVICE_ATTR_RW(fod_circle);
static DEVICE_ATTR_RO(fod_ready);
static DEVICE_ATTR_RW(fod_brightness);
static DEVICE_ATTR_RO(cell_id);
static DEVICE_ATTR_RW(hbm_nits);
static DEVICE_ATTR_RW(hbm_max_nits);
static DEVICE_ATTR_RO(current_nits);
static DEVICE_ATTR_RW(hbm_commit_phase);
static DEVICE_ATTR_RW(vrr_fps);
static DEVICE_ATTR_RW(acl_mode);

static struct attribute *ana38407_bl_attrs[] = {
	&dev_attr_fod_mode.attr,
	&dev_attr_fod_circle.attr,
	&dev_attr_fod_ready.attr,
	&dev_attr_fod_brightness.attr,
	&dev_attr_cell_id.attr,
	&dev_attr_hbm_nits.attr,
	&dev_attr_hbm_max_nits.attr,
	&dev_attr_current_nits.attr,
	&dev_attr_hbm_commit_phase.attr,
	&dev_attr_vrr_fps.attr,
	&dev_attr_acl_mode.attr,
	NULL,
};

static const struct attribute_group ana38407_bl_attr_group = {
	.attrs = ana38407_bl_attrs,
};

static struct backlight_device *ana38407_create_backlight(struct ana38407 *ctx)
{
	struct device *dev = &ctx->dsi->dev;
	const struct backlight_properties props = {
		.type = BACKLIGHT_RAW,
		.brightness = ANA38407_MAX_DBV,
		.max_brightness = ANA38407_MAX_DBV,
		.power = BACKLIGHT_POWER_OFF,
	};

	return devm_backlight_device_register(dev, dev_name(dev), dev, ctx,
					      &ana38407_bl_ops, &props);
}

/*
 * DSC config decoded from the panel's PPS (WT 0x0A ...): DSC 1.1, 2560x1600,
 * two 1280x100 slices, 8 bpc, 8.0 bpp.  The rc_buf_thresh / rc_range_params are
 * the DSC 8 bpp spec-standard tables (identical across 8 bpp panels).  The msm
 * DSI host fills convert_rgb/line_buf_depth and calls
 * drm_dsc_compute_rc_parameters() for the derived fields, so those are left out.
 */
static const struct drm_dsc_config ana38407_dsc_template = {
	.dsc_version_major = 1,
	.dsc_version_minor = 1,
	.slice_height = 100,
	.slice_width = 1280,
	.slice_count = 2,
	.bits_per_component = 8,
	.bits_per_pixel = 8 << 4,
	.block_pred_enable = true,
	.pic_width = 2560,
	.pic_height = 1600,
	.rc_buf_thresh = {
		14, 28, 42, 56, 70, 84, 98, 105, 112, 119, 121, 123, 125, 126
	},
	.rc_model_size = DSC_RC_MODEL_SIZE_CONST,
	.rc_edge_factor = DSC_RC_EDGE_FACTOR_CONST,
	.rc_tgt_offset_high = DSC_RC_TGT_OFFSET_HI_CONST,
	.rc_tgt_offset_low = DSC_RC_TGT_OFFSET_LO_CONST,
	.mux_word_size = DSC_MUX_WORD_SIZE_8_10_BPC,
	.line_buf_depth = 9,
	.first_line_bpg_offset = 12,
	.initial_xmit_delay = 512,
	.initial_offset = 6144,
	.rc_quant_incr_limit0 = 11,
	.rc_quant_incr_limit1 = 11,
	.rc_range_params = {
		{ 0,  4, DSC_BPG_OFFSET(2)},
		{ 0,  4, DSC_BPG_OFFSET(0)},
		{ 1,  5, DSC_BPG_OFFSET(0)},
		{ 1,  6, DSC_BPG_OFFSET(-2)},
		{ 3,  7, DSC_BPG_OFFSET(-4)},
		{ 3,  7, DSC_BPG_OFFSET(-6)},
		{ 3,  7, DSC_BPG_OFFSET(-8)},
		{ 3,  8, DSC_BPG_OFFSET(-8)},
		{ 3,  9, DSC_BPG_OFFSET(-8)},
		{ 3, 10, DSC_BPG_OFFSET(-10)},
		{ 5, 10, DSC_BPG_OFFSET(-10)},
		{ 5, 11, DSC_BPG_OFFSET(-12)},
		{ 5, 11, DSC_BPG_OFFSET(-12)},
		{ 9, 12, DSC_BPG_OFFSET(-12)},
		{12, 13, DSC_BPG_OFFSET(-12)},
	},
	.slice_chunk_size = 1280,
};

static void ana38407_dsc_config(struct ana38407 *ctx)
{
	ctx->dsc = ana38407_dsc_template;
}

static struct ana38407 *ana38407_cover_ctx;
static struct ana38407 *ana38407_active_ctx;

unsigned int ana38407_get_hbm_commit_phase(void)
{
	struct ana38407 *ctx = READ_ONCE(ana38407_active_ctx);

	return ctx ? READ_ONCE(ctx->hbm_commit_phase) : 0;
}
EXPORT_SYMBOL_GPL(ana38407_get_hbm_commit_phase);

int ana38407_atomic_set_hbm(unsigned int req)
{
	struct ana38407 *ctx = READ_ONCE(ana38407_active_ctx);
	int ret = 0;

	if (!ctx)
		return 0;
	if (req != 0 &&
	    (req < ANA38407_HBM_MIN_NITS || req > ANA38407_HBM_MAX_NITS))
		return -EINVAL;

	mutex_lock(&ctx->lock);
	if (!ctx->prepared || !ctx->enabled)
		goto out_unlock;

	if (ctx->fod_mode) {
		if (req == 0) {
			cancel_delayed_work(&ctx->hbm_watchdog);
			ctx->hbm_nits = 0;
		} else if (ctx->hbm_max_nits < ANA38407_HBM_MIN_NITS) {
			cancel_delayed_work(&ctx->hbm_watchdog);
			ctx->hbm_nits = 0;
			ret = -EBUSY;
		} else {
			ctx->hbm_nits = min_t(unsigned int, req,
					      ctx->hbm_max_nits);
			mod_delayed_work(system_dfl_wq, &ctx->hbm_watchdog,
					 msecs_to_jiffies(ANA38407_HBM_WATCHDOG_MS));
		}
		goto out_unlock;
	}

	if (req == 0) {
		ret = ana38407_hbm_cleanup_locked(ctx);
		goto out_unlock;
	}

	if (ctx->hbm_max_nits < ANA38407_HBM_MIN_NITS) {
		ana38407_hbm_cleanup_locked(ctx);
		ret = -EBUSY;
		goto out_unlock;
	}

	req = min_t(unsigned int, req, ctx->hbm_max_nits);
	if (ctx->hbm_nits != req) {
		ret = ana38407_write_hbm_locked(ctx, req);
		if (ret) {
			ana38407_write_hbm_locked(ctx, 0);
			ctx->hbm_nits = 0;
			cancel_delayed_work(&ctx->hbm_watchdog);
			goto out_unlock;
		}
		ctx->hbm_nits = req;
	}
	mod_delayed_work(system_dfl_wq, &ctx->hbm_watchdog,
			 msecs_to_jiffies(ANA38407_HBM_WATCHDOG_MS));

out_unlock:
	mutex_unlock(&ctx->lock);
	return ret;
}
EXPORT_SYMBOL_GPL(ana38407_atomic_set_hbm);

static void ana38407_cover_work(struct work_struct *work)
{
	struct ana38407 *ctx = container_of(work, struct ana38407, cover_work);

	mutex_lock(&ctx->lock);
	if (READ_ONCE(ctx->cover_closed)) {
		if (ctx->fod_circle || ctx->fod_mode)
			ana38407_fod_cleanup_locked(ctx);
		if (ctx->hbm_nits)
			ana38407_hbm_cleanup_locked(ctx);
		if (ctx->prepared)
			ana38407_write_brightness_locked(ctx, 0);
	}
	mutex_unlock(&ctx->lock);

	if (ctx->panel.backlight)
		backlight_update_status(ctx->panel.backlight);
}

static void ana38407_cover_event(struct input_handle *handle,
				 unsigned int type, unsigned int code, int value)
{
	struct ana38407 *ctx = READ_ONCE(ana38407_cover_ctx);

	if (!ctx || type != EV_SW || code != SW_LID)
		return;

	WRITE_ONCE(ctx->cover_closed, value);
	schedule_work(&ctx->cover_work);
}

static int ana38407_cover_connect(struct input_handler *handler,
				  struct input_dev *dev,
				  const struct input_device_id *id)
{
	struct input_handle *handle;
	int ret;

	/*
	 * The gpio-keys hall also reports SW_LID, but the folio cover is only
	 * reliable through the Wacom digitiser's 0x0d notification.
	 */
	if (strcmp(dev->name, "Wacom WEZ01 S Pen"))
		return -ENODEV;

	handle = kzalloc(sizeof(*handle), GFP_KERNEL);
	if (!handle)
		return -ENOMEM;

	handle->dev = dev;
	handle->handler = handler;
	handle->name = "ana38407-cover";

	ret = input_register_handle(handle);
	if (ret) {
		kfree(handle);
		return ret;
	}

	ret = input_open_device(handle);
	if (ret) {
		input_unregister_handle(handle);
		kfree(handle);
		return ret;
	}

	if (test_bit(SW_LID, dev->sw)) {
		struct ana38407 *ctx = READ_ONCE(ana38407_cover_ctx);

		if (ctx) {
			WRITE_ONCE(ctx->cover_closed, true);
			schedule_work(&ctx->cover_work);
		}
	}

	return 0;
}

static void ana38407_cover_disconnect(struct input_handle *handle)
{
	input_close_device(handle);
	input_unregister_handle(handle);
	kfree(handle);
}

static const struct input_device_id ana38407_cover_ids[] = {
	{
		.flags = INPUT_DEVICE_ID_MATCH_EVBIT,
		.evbit = { BIT_MASK(EV_SW) },
	},
	{ }
};

static struct input_handler ana38407_cover_handler = {
	.event = ana38407_cover_event,
	.connect = ana38407_cover_connect,
	.disconnect = ana38407_cover_disconnect,
	.name = "ana38407-cover",
	.id_table = ana38407_cover_ids,
};

static void ana38407_cover_cleanup(void *data)
{
	struct ana38407 *ctx = data;

	WRITE_ONCE(ana38407_cover_ctx, NULL);
	input_unregister_handler(&ana38407_cover_handler);
	cancel_work_sync(&ctx->cover_work);
}

static int ana38407_probe(struct mipi_dsi_device *dsi)
{
	struct device *dev = &dsi->dev;
	struct ana38407 *ctx;
	int ret;

	ctx = devm_drm_panel_alloc(dev, struct ana38407, panel,
				   &ana38407_panel_funcs,
				   DRM_MODE_CONNECTOR_DSI);
	if (IS_ERR(ctx))
		return PTR_ERR(ctx);

	ret = devm_regulator_bulk_get_const(dev, ARRAY_SIZE(ana38407_supplies),
					    ana38407_supplies, &ctx->supplies);
	if (ret < 0)
		return dev_err_probe(dev, ret, "failed to get panel regulators\n");

	ctx->reset_gpio = devm_gpiod_get(dev, "reset", GPIOD_OUT_HIGH);
	if (IS_ERR(ctx->reset_gpio))
		return dev_err_probe(dev, PTR_ERR(ctx->reset_gpio),
				     "failed to get reset gpio\n");

	ctx->dsi = dsi;
	mipi_dsi_set_drvdata(dsi, ctx);
	mutex_init(&ctx->lock);
	INIT_DELAYED_WORK(&ctx->fod_watchdog, ana38407_fod_watchdog_work);
	INIT_DELAYED_WORK(&ctx->hbm_watchdog, ana38407_hbm_watchdog_work);
	INIT_DELAYED_WORK(&ctx->dimming_restore, ana38407_dimming_restore_work);
	ctx->user_brightness = ana38407_normal_dbv[ANA38407_BL_LEVELS - 1];
	ctx->fod_brightness = ANA38407_FOD_BRIGHTNESS;
	ctx->hbm_max_nits = ANA38407_HBM_MAX_NITS;
	ctx->vrr_fps = 120;
	ctx->acl_mode = 0;

	dsi->lanes = 4;
	dsi->format = MIPI_DSI_FMT_RGB888;
	dsi->mode_flags = MIPI_DSI_MODE_LPM | MIPI_DSI_CLOCK_NON_CONTINUOUS;

	ctx->panel.prepare_prev_first = true;

	ctx->panel.backlight = ana38407_create_backlight(ctx);
	if (IS_ERR(ctx->panel.backlight))
		return dev_err_probe(dev, PTR_ERR(ctx->panel.backlight),
				     "failed to create backlight\n");

	INIT_WORK(&ctx->cover_work, ana38407_cover_work);
	WRITE_ONCE(ana38407_cover_ctx, ctx);
	ret = input_register_handler(&ana38407_cover_handler);
	if (ret) {
		WRITE_ONCE(ana38407_cover_ctx, NULL);
		return dev_err_probe(dev, ret,
				     "failed to register cover input handler\n");
	}
	ret = devm_add_action_or_reset(dev, ana38407_cover_cleanup, ctx);
	if (ret)
		return ret;

	ret = sysfs_create_group(&ctx->panel.backlight->dev.kobj,
				 &ana38407_bl_attr_group);
	if (ret)
		return dev_err_probe(dev, ret,
				     "failed to create fingerprint controls\n");

	drm_panel_add(&ctx->panel);

	ana38407_dsc_config(ctx);
	dsi->dsc = &ctx->dsc;

	ret = mipi_dsi_attach(dsi);
	if (ret < 0) {
		drm_panel_remove(&ctx->panel);
		sysfs_remove_group(&ctx->panel.backlight->dev.kobj,
				   &ana38407_bl_attr_group);
		return dev_err_probe(dev, ret, "failed to attach to DSI host\n");
	}
	WRITE_ONCE(ana38407_active_ctx, ctx);

	return 0;
}

static void ana38407_remove(struct mipi_dsi_device *dsi)
{
	struct ana38407 *ctx = mipi_dsi_get_drvdata(dsi);
	int ret;

	WRITE_ONCE(ana38407_active_ctx, NULL);
	devm_release_action(&dsi->dev, ana38407_cover_cleanup, ctx);

	sysfs_remove_group(&ctx->panel.backlight->dev.kobj,
			   &ana38407_bl_attr_group);
	mutex_lock(&ctx->lock);
	if (ctx->prepared) {
		ana38407_fod_cleanup_locked(ctx);
		ana38407_hbm_cleanup_locked(ctx);
	}
	mutex_unlock(&ctx->lock);
	cancel_delayed_work_sync(&ctx->fod_watchdog);
	cancel_delayed_work_sync(&ctx->hbm_watchdog);
	cancel_delayed_work_sync(&ctx->dimming_restore);

	ret = mipi_dsi_detach(dsi);
	if (ret < 0)
		dev_err(&dsi->dev, "failed to detach from DSI host: %d\n", ret);

	drm_panel_remove(&ctx->panel);
}

static const struct of_device_id ana38407_of_match[] = {
	{ .compatible = "samsung,ana38407-amsa10fa01" },
	{ }
};
MODULE_DEVICE_TABLE(of, ana38407_of_match);

static struct mipi_dsi_driver ana38407_driver = {
	.probe = ana38407_probe,
	.remove = ana38407_remove,
	.driver = {
		.name = "panel-samsung-ana38407",
		.of_match_table = ana38407_of_match,
	},
};
module_mipi_dsi_driver(ana38407_driver);

MODULE_DESCRIPTION("Samsung ANA38407 AMSA10FA01 (gts9) DSI panel driver");
MODULE_LICENSE("GPL");
