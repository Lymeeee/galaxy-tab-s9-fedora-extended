// SPDX-License-Identifier: GPL-2.0-only
/*
 * Silicon Mitus SM5440 2:1 direct charger for the Samsung SM-X710.
 *
 * This is a deliberately small mainline-first driver.  Linux TCPM owns USB-PD
 * policy; this driver only requests a conservative PPS operating point, hands
 * the battery path over from SM5714, and programs the board's charge pump using
 * the register sequence published in Samsung's GPL source.  Every failure
 * turns the pump off and restores the fixed-PD switching charger.
 *
 * Direct charging is off by default -- see the direct_charge parameter below.
 */

#include <linux/bitops.h>
#include <linux/delay.h>
#include <linux/hwmon.h>
#include <linux/i2c.h>
#include <linux/kstrtox.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/power_supply.h>
#include <linux/suspend.h>
#include <linux/sysfs.h>
#include <linux/workqueue.h>

/*
 * Interrupt latches.  They are read-to-clear, and they are the only thing that
 * says *why* the chip cut the pump off -- otherwise a stop is just "CHG_ON went
 * away".  Bit names follow Silicon Mitus' own driver header.
 */
#define SM5440_REG_INT1			0x00
#define SM5440_REG_INT3			0x02
#define  SM5440_INT1_VOUTOVP		BIT(4)
#define  SM5440_INT1_VBATOVP		BIT(3)
#define  SM5440_INT3_VBUSOVP		BIT(7)
#define  SM5440_INT3_VBUSUVLO		BIT(6)
#define  SM5440_INT3_THEMSHDN		BIT(3)
#define  SM5440_INT3_STUP_FAIL		BIT(2)
#define  SM5440_INT3_REVBLK		BIT(1)
#define  SM5440_INT3_CFLY_SHORT		BIT(0)
#define SM5440_REG_STATUS1		0x08
#define SM5440_REG_STATUS3		0x0a
#define  SM5440_STATUS3_VBUSPOK		BIT(5)
#define SM5440_REG_CNTL1		0x0c
#define  SM5440_CNTL1_SW_RESET		BIT(0)
#define  SM5440_CNTL1_WDT_EN		BIT(7)
#define  SM5440_CNTL1_WDT_30S		(4 << 4)
#define SM5440_REG_CNTL2		0x0d
#define SM5440_REG_CNTL3		0x0e
#define SM5440_REG_CNTL4		0x0f
#define SM5440_REG_CNTL5		0x10
#define  SM5440_CNTL5_OP_MODE_MASK	GENMASK(3, 2)
#define  SM5440_CNTL5_CHG_ON		BIT(2)
#define SM5440_REG_CNTL6		0x11
#define SM5440_REG_CNTL7		0x12
#define SM5440_REG_VBUSCNTL		0x13
#define SM5440_REG_VBATCNTL		0x14
#define SM5440_REG_VOUTCNTL		0x15
#define SM5440_REG_IBUSCNTL		0x16
#define SM5440_REG_PRTNCNTL		0x19
#define SM5440_REG_THEMCNTL1		0x1a
#define SM5440_REG_ADCCNTL1		0x1c
#define  SM5440_ADCCNTL1_AVG_32		BIT(3)
#define  SM5440_ADCCNTL1_CONTINUOUS	BIT(1)
#define  SM5440_ADCCNTL1_ENABLE	BIT(0)
#define SM5440_REG_ADCCNTL2		0x1d
#define SM5440_REG_ADC_VBUS1		0x1e
#define SM5440_REG_ADC_IBUS1		0x22
#define SM5440_REG_ADC_DIETEMP		0x26
#define SM5440_REG_ADC_VBAT1		0x27
#define SM5440_REG_DEVICEID		0x2b

#define SM5440_POLL_MS			1000
#define SM5440_RETRY_MS			2000
#define SM5440_MAX_RETRY_MS		30000
#define SM5440_QUIET_RETRY_MS		300000
#define SM5440_MAX_FAILS		5
#define SM5440_RESUME_DELAY_MS		2000
#define SM5440_AC_OFFLINE_GRACE_MS	4000
#define SM5440_HOLD_START_GRACE_MS	12000
#define SM5440_HOLD_NOPPS_MS		20000
#define SM5440_ATTACH_SETTLE_MS		1500

/*
 * TCPM answers -EAGAIN while its state machine is not in SNK_READY, or while the
 * source has not signalled SinkTxOK yet.  That is a "try again" condition, not
 * a failure, so the PD properties are retried briefly before giving up.
 *
 * Also pace consecutive PPS Requests during initial negotiation: firing
 * ONLINE=2 -> CURRENT_NOW -> VOLTAGE_NOW back-to-back at 0 ms right after
 * PS_RDY races the adapter's post-transition window / SinkTxNG update and
 * triggers Soft Resets (silent fallback to fixed 9 V/3 A) or Hard Resets
 * (VBUS drop and adapters dropping PPS APDO until a CC detach).
 */
#define SM5440_PD_RETRY_MS		200
#define SM5440_PD_RETRIES		5
#define SM5440_PD_PACE_MS		200

#define SM5440_INITIAL_IBUS_MA		1800
#define SM5440_VBATREG_MV		4400

/*
 * How much input current to ask the adapter for.
 *
 * The board's own budget is 3 A at 9 V (Samsung's board data), which is also what
 * a standard USB-C cable is rated for, so that is the default.  An e-marked 5 A
 * cable and an adapter that grants it can go higher; whatever the source refuses
 * is discovered at run time by walking down from this value.
 */
#define SM5440_MAX_PPS_MA		3000
#define SM5440_PPS_CAP_MA		5000
#define SM5440_MIN_PPS_MA		1800
#define SM5440_PPS_STEP_MA		250
#define SM5440_PPS_FINE_STEP_MA		50
#define SM5440_IBUS_MARGIN_MA		300
#define SM5440_PPS_V_STEP_MV		20
#define SM5440_PPS_RAMP_MAX_STEP_MV	360
#define SM5440_PPS_DROP_MAX_STEP_MV	80
#define SM5440_REFRESH_MS		4000
#define SM5440_IBUS_DEADBAND_MA		100
#define SM5440_CV_VBAT_MV		4400
#define SM5440_CV_EXIT_MA		1200
#define SM5440_CV_EXIT_POLLS		3

/* Thermal step-down bands inside the 2:1 charge pump (0.1 C units). */
#define SM5440_THERM_L1_PACK_C		400
#define SM5440_THERM_L1_PACK_REC_C	385
#define SM5440_THERM_L1_DIE_C		950
#define SM5440_THERM_L1_DIE_REC_C	900
#define SM5440_THERM_L1_MA		3000

#define SM5440_THERM_L2_PACK_C		425
#define SM5440_THERM_L2_PACK_REC_C	410
#define SM5440_THERM_L2_DIE_C		1020
#define SM5440_THERM_L2_DIE_REC_C	970
#define SM5440_THERM_L2_MA		2000

/*
 * A user-space charge mode can pin the system awake so the PPS contract keeps
 * being refreshed with the panel off.  Cap that hold so a crashed helper can
 * never block suspend indefinitely.
 */
#define SM5440_HOLD_MAX_MS		(4 * 60 * 60 * 1000)
#define SM5440_HOLD_STALE_MS		5000

static unsigned int max_pps_ma = SM5440_MAX_PPS_MA;
module_param(max_pps_ma, uint, 0644);
MODULE_PARM_DESC(max_pps_ma,
		 "Highest PPS input current to request, in mA (default 3000, max 5000)");

static bool live_pps_refresh = true;
module_param(live_pps_refresh, bool, 0644);
MODULE_PARM_DESC(live_pps_refresh,
		 "Refresh PPS contract without turning off the charge pump (default true)");

/*
 * Board tuning from the X710 device tree (sm5440,freq = 850, freq_siop = 450
 * 650, r_ttl = 320000): the vendor driver drops the pump's switching frequency
 * at low charge current and keeps the drop across the cable and connector in
 * the PPS operating point.  Samsung caps this board's PD path at 9 V.
 */
#define SM5440_FREQUENCY_KHZ		850
#define SM5440_FREQUENCY_SIOP2_KHZ	650
#define SM5440_FREQUENCY_SIOP1_KHZ	450
#define SM5440_SIOP_LEV1_MA		1100
#define SM5440_SIOP_LEV2_MA		1700
#define SM5440_SIOP_HYST_MA		100
#define SM5440_R_TTL_MILLIOHM		320
#define SM5440_R_INIT_MILLIOHM		240
#define SM5440_R_MIN_MILLIOHM		100
#define SM5440_R_MAX_MILLIOHM		1500
#define SM5440_PUMP_PATH_MILLIOHM	150
#define SM5440_EXTRA_HEADROOM_MV	200
/*
 * The vendor's own ceiling: its dc_vbus_ovp_th is 11 V.  Allow up to 10.8 V
 * (200 mV margin below hardware VBUS_OVP) so high-resistance long cables can
 * pull extra IR-drop compensation safely without tripping OVP on sudden load-off.
 */
#define SM5440_MAX_PPS_MV		10800

/*
 * Direct charging is opt-in.
 *
 * The pump needs a programmable supply, so this driver re-requests a PPS
 * operating point every two seconds for as long as it runs.  On this board that
 * request path, not the pump, is the fragile part: a keep-alive Request that
 * lands while the source re-applies its output trips the chip's reverse-blocking
 * comparator (measured: INT3 bit 1 latched, CHG_ON cleared by the chip itself),
 * and after enough of those the SM5714 TCPC stops answering on i2c, after which
 * every further Request fails with -EAGAIN ("port not ready") for the rest of
 * the boot.  Meanwhile the SM5714 switching charger on the fixed 9 V contract --
 * which is what Samsung's own board data programs -- holds the same pack current
 * (measured 2.4-2.8 A at this pack voltage) with none of that churn.
 *
 * The switch is the charger driver's fast_charge attribute, which
 * gnome-gts9wifi and /usr/libexec/gts9wifi-device-control drive: turning it off
 * hands the pack straight back to the switching path, which is what a stock
 * tablet uses.
 */
int sm5714_battery_set_direct_charge(bool active);
bool sm5714_battery_fast_charge_enabled(void);
int sm5714_usbpd_reset_cc_source(void);

struct sm5440_direct {
	struct device *dev;
	struct i2c_client *client;
	struct power_supply *tcpm;
	struct power_supply *battery;
	struct mutex lock;
	struct delayed_work work;
	struct work_struct psy_event_work;
	int target_mv;
	int target_ma;
	int pps_cap_ma;
	int r_cable_mohm;
	int cur_freq_khz;
	int thermal_level;
	int last_vbus_mv;
	int last_ibus_ma;
	int last_vbat_mv;
	int last_die_temp;
	unsigned int cv_low_polls;
	unsigned int fails;
	unsigned int pps_notsupp_fails;
	bool active;
	bool negotiating;
	bool reattach_reset;
	bool cv_completed;
	bool park_on_refresh;
	bool suspending;
	bool hold;
	bool resume_cc_reset_pending;
	bool runtime_cc_reset_done;
	unsigned long last_pps_req;
	unsigned long hold_since;
	unsigned long hold_deadline;
	unsigned long last_poll;
	unsigned long last_active;
	unsigned long last_pps_jiffies;
	unsigned long attach_settle_until;
	unsigned long resume_until;
	unsigned long cc_reset_until;
	unsigned long offline_since;
	int cached_online;
	int cached_capacity;
	int cached_cap_limit;
	bool cached_fast_charge;
	unsigned int bad_polls;
	const char *hold_clear;
	struct notifier_block pm_nb;
	struct notifier_block psy_nb;
};

static int sm5440_update_bits(struct sm5440_direct *sm, u8 reg, u8 mask,
			      u8 val)
{
	int old;

	old = i2c_smbus_read_byte_data(sm->client, reg);
	if (old < 0)
		return old;

	return i2c_smbus_write_byte_data(sm->client, reg,
					 (old & ~mask) | (val & mask));
}

static int sm5440_read_adc_pair(struct sm5440_direct *sm, u8 reg)
{
	int high, low;

	high = i2c_smbus_read_byte_data(sm->client, reg);
	if (high < 0)
		return high;
	low = i2c_smbus_read_byte_data(sm->client, reg + 1);
	if (low < 0)
		return low;

	return (high << 5) | (low >> 3);
}

static int sm5440_adc_vbus_mv(struct sm5440_direct *sm)
{
	int raw = sm5440_read_adc_pair(sm, SM5440_REG_ADC_VBUS1);

	return raw < 0 ? raw : 4096 + raw;
}

static int sm5440_adc_ibus_ma(struct sm5440_direct *sm)
{
	int raw = sm5440_read_adc_pair(sm, SM5440_REG_ADC_IBUS1);

	return raw < 0 ? raw : (raw * 625) / 1000;
}

static int sm5440_adc_vbat_mv(struct sm5440_direct *sm)
{
	int raw = sm5440_read_adc_pair(sm, SM5440_REG_ADC_VBAT1);

	return raw < 0 ? raw : 2048 + (raw * 500) / 1000;
}

static int sm5440_adc_die_temp(struct sm5440_direct *sm)
{
	int raw = i2c_smbus_read_byte_data(sm->client,
					   SM5440_REG_ADC_DIETEMP);

	return raw < 0 ? raw : 225 + raw * 5;
}

static int sm5440_psy_get(struct power_supply *psy,
			  enum power_supply_property prop)
{
	union power_supply_propval val;
	int ret;

	ret = power_supply_get_property(psy, prop, &val);
	return ret ? ret : val.intval;
}

static bool sm5440_tcpm_is_pd(struct sm5440_direct *sm)
{
	int usb_type = sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_USB_TYPE);

	return usb_type == POWER_SUPPLY_USB_TYPE_PD ||
	       usb_type == POWER_SUPPLY_USB_TYPE_PD_PPS;
}

static int sm5440_psy_set(struct power_supply *psy,
			  enum power_supply_property prop, int value)
{
	union power_supply_propval val = { .intval = value };

	return power_supply_set_property(psy, prop, &val);
}

static int sm5440_psy_retry(struct sm5440_direct *sm,
			    enum power_supply_property prop, int value)
{
	int ret = -EAGAIN;
	int i;

	for (i = 0; i < SM5440_PD_RETRIES && ret == -EAGAIN; i++) {
		if (i)
			msleep(SM5440_PD_RETRY_MS);
		ret = sm5440_psy_set(sm->tcpm, prop, value);
	}

	return ret;
}

static int sm5440_cable_mohm(const struct sm5440_direct *sm)
{
	return sm->r_cable_mohm ?: SM5440_R_INIT_MILLIOHM;
}

static void sm5440_update_cable_resistance(struct sm5440_direct *sm,
					   int vbus_mv, int ibus_ma)
{
	int drop_mv, sample_mohm;

	if (ibus_ma < 800 || vbus_mv <= 0 || sm->target_mv <= vbus_mv)
		return;

	drop_mv = sm->target_mv - vbus_mv;
	sample_mohm = clamp((drop_mv * 1000) / ibus_ma,
			    SM5440_R_MIN_MILLIOHM, SM5440_R_MAX_MILLIOHM);
	if (!sm->r_cable_mohm)
		sm->r_cable_mohm = sample_mohm;
	else
		sm->r_cable_mohm = (sm->r_cable_mohm * 3 + sample_mohm) / 4;
}

/*
 * The pump halves the bus, so the operating point has to carry twice the cell
 * voltage plus the drop across the cable and connector plus a small margin.
 * Start from a slightly conservative cable-drop estimate (R_INIT) on a fresh
 * attach, and reuse the learned cable resistance on subsequent restarts so
 * high-resistance long cables immediately get proper IR compensation.
 */
static int sm5440_pps_target_mv(const struct sm5440_direct *sm, int ma,
				int vbat_uv)
{
	int r_mohm = sm5440_cable_mohm(sm);
	int headroom = DIV_ROUND_UP(ma * r_mohm, 1000) +
		       SM5440_EXTRA_HEADROOM_MV;
	int mv = DIV_ROUND_UP((vbat_uv / 1000) * 2 + headroom,
			      SM5440_PPS_V_STEP_MV) * SM5440_PPS_V_STEP_MV;

	return clamp(mv, 8200, SM5440_MAX_PPS_MV);
}

/*
 * The chip's own input limit, kept a little above the requested PPS current so
 * the pump is not the thing throttling the contract, the way the vendor does it
 * (ibuslim = ci_gl + SM5440_CI_OFFSET).  IBUSCNTL encodes 50 mA per step up to
 * 0x7f, i.e. 6350 mA.
 */
static int sm5440_set_ibus_limit(struct sm5440_direct *sm, int ma)
{
	int limit = clamp_val(ma + SM5440_IBUS_MARGIN_MA, 0, 6350);

	return i2c_smbus_write_byte_data(sm->client, SM5440_REG_IBUSCNTL,
					 limit / 50);
}

/*
 * Give the pump as much current as the adapter will grant.
 *
 * tcpm_aug_set_op_curr() answers -EINVAL both for a current above the source's
 * PPS APDO and for one whose power lands under the port's operating_snk_mw
 * (15 W on this board), and -EAGAIN while the port is not ready -- so walking
 * down from the board's budget discovers the adapter's real limit without the
 * driver having to read the source capabilities out of sysfs.  A rejected step is
 * answered before any PD traffic, so walking costs no bus activity, and the pump
 * is still off here, so the negotiations it does trigger cannot trip REVBLK.
 */
static int sm5440_negotiate_pps(struct sm5440_direct *sm, int vbat_uv,
				int *target_ma, int *target_mv)
{
	int max_ma = clamp_val(max_pps_ma, SM5440_MIN_PPS_MA,
			       SM5440_PPS_CAP_MA);
	int ma;
	int ret;

	/* Align requested cap down to the USB-PD PPS 50 mA resolution. */
	max_ma = (max_ma / SM5440_PPS_FINE_STEP_MA) * SM5440_PPS_FINE_STEP_MA;

	WRITE_ONCE(sm->negotiating, true);
	ret = sm5440_psy_retry(sm, POWER_SUPPLY_PROP_ONLINE, 2);
	if (ret) {
		WRITE_ONCE(sm->negotiating, false);
		return ret;
	}
	if (sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_ONLINE) != 2) {
		ret = -EAGAIN;
		goto fixed;
	}
	msleep(SM5440_PD_PACE_MS);

	/*
	 * Coarse 250 mA walk down from max_ma to locate the adapter's APDO
	 * ceiling quickly.  Rejected steps return -EINVAL in TCPM without any
	 * PD wire traffic.
	 */
	for (ma = max_ma; ma >= SM5440_MIN_PPS_MA; ma -= SM5440_PPS_STEP_MA) {
		ret = sm5440_psy_retry(sm, POWER_SUPPLY_PROP_CURRENT_NOW,
				       ma * 1000);
		if (!ret || ret != -EINVAL)
			break;
	}
	if (ret)
		goto fixed;
	if (sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_ONLINE) != 2) {
		ret = -EAGAIN;
		goto fixed;
	}
	msleep(SM5440_PD_PACE_MS);

	/*
	 * Fine 50 mA probe above the coarse match so adapters with non-250 mA
	 * APDO caps (e.g. 3.25 A, 4.05 A, 4.1 A) are utilized to their exact
	 * 50 mA step without wasting 1-2 W.
	 */
	if (ma < max_ma) {
		int fine_top = min(ma + SM5440_PPS_STEP_MA -
				   SM5440_PPS_FINE_STEP_MA, max_ma);
		int fine;

		for (fine = fine_top; fine > ma;
		     fine -= SM5440_PPS_FINE_STEP_MA) {
			int fine_ret = sm5440_psy_retry(
				sm, POWER_SUPPLY_PROP_CURRENT_NOW, fine * 1000);

			if (!fine_ret) {
				ma = fine;
				if (sm5440_psy_get(sm->tcpm,
						   POWER_SUPPLY_PROP_ONLINE) != 2) {
					ret = -EAGAIN;
					goto fixed;
				}
				msleep(SM5440_PD_PACE_MS);
				break;
			}
			if (fine_ret != -EINVAL) {
				ret = fine_ret;
				goto fixed;
			}
		}
	}

	*target_ma = ma;
	*target_mv = sm5440_pps_target_mv(sm, ma, vbat_uv);
	ret = sm5440_psy_retry(sm, POWER_SUPPLY_PROP_VOLTAGE_NOW,
			       *target_mv * 1000);
	if (ret)
		goto fixed;
	if (sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_ONLINE) != 2) {
		dev_warn(sm->dev,
			 "PPS contract dropped to fixed PD during negotiation\n");
		ret = -EAGAIN;
		goto fixed;
	}

	WRITE_ONCE(sm->negotiating, false);
	dev_info(sm->dev, "PPS contract requested: %d mV/%d mA\n",
		 *target_mv, *target_ma);
	return 0;

fixed:
	if (sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_ONLINE) == 2) {
		msleep(SM5440_PD_PACE_MS);
		sm5440_psy_retry(sm, POWER_SUPPLY_PROP_ONLINE, 1);
	}
	WRITE_ONCE(sm->negotiating, false);
	return ret;
}

/*
 * Compute the closed-loop PPS VBUS target for live operation.
 *
 * Uses the learned cable resistance plus pump path resistance for proportional
 * stepping (up to 360 mV/step up when far from OVP, 80 mV/step down) so even
 * high-resistance long cables converge quickly, while smoothly tapering voltage
 * around SM5440_CV_VBAT_MV (4.40 V) during the CV phase.
 */
static int sm5440_compute_live_target_mv(struct sm5440_direct *sm,
					 int vbus_mv, int ibus_ma, int vbat_mv)
{
	int target_mv = sm->target_mv;
	int floor_mv;

	if (ibus_ma <= 0 || vbat_mv <= 0)
		return target_mv;

	floor_mv = clamp(DIV_ROUND_UP(vbat_mv * 2 + 160,
				      SM5440_PPS_V_STEP_MV) *
			 SM5440_PPS_V_STEP_MV,
			 8200, SM5440_MAX_PPS_MV);

	if (vbat_mv > SM5440_CV_VBAT_MV + 10) {
		int step = (vbat_mv - SM5440_CV_VBAT_MV >= 30) ?
			   (SM5440_PPS_V_STEP_MV * 2) : SM5440_PPS_V_STEP_MV;

		target_mv = max(target_mv - step, floor_mv);
	} else if (ibus_ma > sm->target_ma + SM5440_IBUS_DEADBAND_MA) {
		int over_ma = ibus_ma - sm->target_ma;
		int step = DIV_ROUND_UP(over_ma * 200, 1000);

		step = DIV_ROUND_UP(step, SM5440_PPS_V_STEP_MV) *
		       SM5440_PPS_V_STEP_MV;
		step = clamp(step, SM5440_PPS_V_STEP_MV,
			     SM5440_PPS_DROP_MAX_STEP_MV);
		target_mv = max(target_mv - step, floor_mv);
	} else if (vbat_mv < SM5440_CV_VBAT_MV - 10 &&
		   ibus_ma < sm->target_ma - SM5440_IBUS_DEADBAND_MA) {
		int err_ma = sm->target_ma - ibus_ma;
		int r_eff = sm5440_cable_mohm(sm) + SM5440_PUMP_PATH_MILLIOHM;
		int max_step = (vbus_mv > SM5440_MAX_PPS_MV - 200) ?
			       (SM5440_PPS_V_STEP_MV * 2) :
			       SM5440_PPS_RAMP_MAX_STEP_MV;
		int step = (err_ma * r_eff) / 1000;

		step = (step / SM5440_PPS_V_STEP_MV) * SM5440_PPS_V_STEP_MV;
		step = clamp(step, SM5440_PPS_V_STEP_MV, max_step);
		target_mv = min(target_mv + step, SM5440_MAX_PPS_MV);
	}

	if (target_mv < floor_mv)
		target_mv = floor_mv;

	return target_mv;
}

/*
 * Keep the operating point alive and track target current/voltage.
 *
 * Every power_supply property write sends a full PPS Request in TCPM, which
 * resets the source's PPS keep-alive timer.  Send at most one PD negotiation
 * per call: write CURRENT_NOW when thermal throttling changed target_ma (or
 * for a pure keep-alive when voltage is unchanged), and write VOLTAGE_NOW
 * when the closed-loop voltage moves.
 */
static int sm5440_refresh_pps(struct sm5440_direct *sm, int desired_mv,
			      bool curr_dirty, bool park)
{
	int target_mv = desired_mv;
	int ret;

	if (park) {
		int battery_uv = sm5440_psy_get(sm->battery,
						POWER_SUPPLY_PROP_VOLTAGE_NOW);
		if (battery_uv < 0)
			return battery_uv;

		target_mv = sm5440_pps_target_mv(sm, sm->target_ma, battery_uv);
	}

	if (curr_dirty) {
		ret = sm5440_psy_retry(sm, POWER_SUPPLY_PROP_CURRENT_NOW,
				       sm->target_ma * 1000);
		if (ret)
			return ret;
		if (!park)
			return 0;
	}

	if (abs(target_mv - sm->target_mv) >= SM5440_PPS_V_STEP_MV) {
		if (curr_dirty)
			msleep(SM5440_PD_PACE_MS);
		ret = sm5440_psy_retry(sm, POWER_SUPPLY_PROP_VOLTAGE_NOW,
				       target_mv * 1000);
		if (ret)
			return ret;
		sm->target_mv = target_mv;
		return 0;
	}

	if (curr_dirty)
		return 0;

	return sm5440_psy_retry(sm, POWER_SUPPLY_PROP_CURRENT_NOW,
				sm->target_ma * 1000);
}

static int sm5440_set_freq(struct sm5440_direct *sm, int khz)
{
	int ret;

	if (sm->cur_freq_khz == khz)
		return 0;

	ret = i2c_smbus_write_byte_data(sm->client, SM5440_REG_CNTL7,
					(khz - 250) / 50);
	if (!ret)
		sm->cur_freq_khz = khz;
	return ret;
}

static int sm5440_select_freq(struct sm5440_direct *sm, int ma)
{
	sm->cur_freq_khz = 0;
	if (ma <= SM5440_SIOP_LEV1_MA)
		return sm5440_set_freq(sm, SM5440_FREQUENCY_SIOP1_KHZ);
	if (ma <= SM5440_SIOP_LEV2_MA)
		return sm5440_set_freq(sm, SM5440_FREQUENCY_SIOP2_KHZ);

	return sm5440_set_freq(sm, SM5440_FREQUENCY_KHZ);
}

/*
 * Dynamically step switching frequency down with hysteresis as actual bus
 * current falls (CV taper or thermal step-down) to cut flying-cap switching
 * losses and IC heating.
 */
static void sm5440_update_freq(struct sm5440_direct *sm, int ibus_ma)
{
	int khz = sm->cur_freq_khz;

	if (ibus_ma <= 0)
		return;

	if (khz == SM5440_FREQUENCY_SIOP1_KHZ) {
		if (ibus_ma > SM5440_SIOP_LEV2_MA)
			khz = SM5440_FREQUENCY_KHZ;
		else if (ibus_ma > SM5440_SIOP_LEV1_MA)
			khz = SM5440_FREQUENCY_SIOP2_KHZ;
	} else if (khz == SM5440_FREQUENCY_SIOP2_KHZ) {
		if (ibus_ma > SM5440_SIOP_LEV2_MA)
			khz = SM5440_FREQUENCY_KHZ;
		else if (ibus_ma <= SM5440_SIOP_LEV1_MA - SM5440_SIOP_HYST_MA)
			khz = SM5440_FREQUENCY_SIOP1_KHZ;
	} else {
		if (ibus_ma <= SM5440_SIOP_LEV1_MA - SM5440_SIOP_HYST_MA)
			khz = SM5440_FREQUENCY_SIOP1_KHZ;
		else if (ibus_ma <= SM5440_SIOP_LEV2_MA - SM5440_SIOP_HYST_MA)
			khz = SM5440_FREQUENCY_SIOP2_KHZ;
	}

	sm5440_set_freq(sm, khz);
}

/*
 * Step input current down inside the high-efficiency 2:1 charge pump instead
 * of abruptly falling back to the lower-efficiency switching charger at warm
 * temperatures.
 */
static int sm5440_thermal_target_ma(struct sm5440_direct *sm,
				    int pack_temp, int die_temp)
{
	int lvl = sm->thermal_level;

	if (pack_temp >= SM5440_THERM_L2_PACK_C ||
	    die_temp >= SM5440_THERM_L2_DIE_C) {
		lvl = 2;
	} else if (lvl == 2) {
		if (pack_temp < SM5440_THERM_L2_PACK_REC_C &&
		    die_temp < SM5440_THERM_L2_DIE_REC_C)
			lvl = 1;
	}

	if (lvl < 2) {
		if (pack_temp >= SM5440_THERM_L1_PACK_C ||
		    die_temp >= SM5440_THERM_L1_DIE_C) {
			lvl = 1;
		} else if (lvl == 1 &&
			   pack_temp < SM5440_THERM_L1_PACK_REC_C &&
			   die_temp < SM5440_THERM_L1_DIE_REC_C) {
			lvl = 0;
		}
	}

	if (lvl != sm->thermal_level) {
		sm->thermal_level = lvl;
		dev_info(sm->dev,
			 "direct-charge thermal level -> %d (pack=%d.%dC die=%d.%dC)\n",
			 lvl, pack_temp / 10, abs(pack_temp % 10),
			 die_temp / 10, abs(die_temp % 10));
	}

	if (lvl == 2)
		return min(sm->pps_cap_ma, SM5440_THERM_L2_MA);
	if (lvl == 1)
		return min(sm->pps_cap_ma, SM5440_THERM_L1_MA);
	return sm->pps_cap_ma;
}

static int sm5440_pump_off(struct sm5440_direct *sm)
{
	return sm5440_update_bits(sm, SM5440_REG_CNTL5,
				  SM5440_CNTL5_OP_MODE_MASK, 0);
}

static int sm5440_pump_on(struct sm5440_direct *sm)
{
	int status3 = 0;
	int i;
	int ret;

	ret = sm5440_update_bits(sm, SM5440_REG_CNTL5,
				 SM5440_CNTL5_OP_MODE_MASK,
				 SM5440_CNTL5_CHG_ON);
	if (ret)
		return ret;

	/*
	 * VBUSPOK is set as soon as the pump starts pulling the bus down, which is
	 * well before the 100 ms this used to sleep unconditionally.  Poll for it
	 * instead, keeping the old worst case as the loop bound.
	 */
	for (i = 0; i < 5; i++) {
		msleep(20);
		status3 = i2c_smbus_read_byte_data(sm->client,
						   SM5440_REG_STATUS3);
		if (status3 < 0)
			return status3;
		if (status3 & SM5440_STATUS3_VBUSPOK)
			return 0;
	}

	return -ENOLINK;
}

/*
 * A PPS power_supply write completes before the adapter has necessarily
 * reached the requested voltage, and the chip's reverse-blocking comparator
 * latches REVBLK if the pump is switching across that step.  Let the SM5440's
 * own ADC prove the physical bus is ready before touching CHG_ON.
 */
static int sm5440_wait_vbus_settled(struct sm5440_direct *sm, int target_mv)
{
	int vbus_mv = 0;
	int i;

	/*
	 * The pump is parked while this runs, so every millisecond here is charge
	 * current the pack does not get.  The chip's bus ADC is already averaging
	 * (see ADCCNTL1 in hw_init) and the source has normally re-applied its
	 * output by now, so give it one conversion and then look, rather than
	 * sleeping a fixed 100 ms per attempt and waiting up to three seconds.
	 */
	for (i = 0; i < 30; i++) {
		msleep(i ? 50 : 20);
		vbus_mv = sm5440_adc_vbus_mv(sm);
		if (vbus_mv < 0)
			return vbus_mv;
		if (vbus_mv >= target_mv - 500)
			return 0;
	}

	dev_warn(sm->dev, "PPS bus did not settle: target=%dmV measured=%dmV\n",
		 target_mv, vbus_mv);
	return -ETIMEDOUT;
}

static int sm5440_log_faults(struct sm5440_direct *sm);

/*
 * Keep the programmable contract alive without unnecessarily parking the pump.
 *
 * By default, send a single live PPS Request while CHG_ON stays set so input
 * power holds steady (e.g. 40-45 W) without dropping to 0 mA every 4 seconds.
 * If an adapter dips VBUS during a live Request and trips REVBLK, fall back
 * to parking the pump across refreshes for the remainder of this attach.
 */
static int sm5440_renegotiate_pps(struct sm5440_direct *sm, int desired_mv,
				  bool curr_dirty)
{
	bool park = !live_pps_refresh || sm->park_on_refresh;
	int ret;

	if (!park) {
		int op_mode, status3;

		ret = sm5440_refresh_pps(sm, desired_mv, curr_dirty, false);
		if (ret)
			return ret;

		sm->last_pps_req = jiffies;
		msleep(20);
		op_mode = i2c_smbus_read_byte_data(sm->client,
						   SM5440_REG_CNTL5);
		status3 = i2c_smbus_read_byte_data(sm->client,
						   SM5440_REG_STATUS3);
		if (op_mode < 0)
			return op_mode;
		if (status3 < 0)
			return status3;
		if (!(op_mode & SM5440_CNTL5_CHG_ON) ||
		    !(status3 & SM5440_STATUS3_VBUSPOK)) {
			int int3 = sm5440_log_faults(sm);

			if (int3 > 0 && (int3 & SM5440_INT3_REVBLK)) {
				sm->park_on_refresh = true;
				dev_info(sm->dev,
					 "live PPS refresh tripped REVBLK; falling back to parked refresh\n");
			}
			return -EAGAIN;
		}
		return 0;
	}

	ret = sm5440_pump_off(sm);
	if (ret)
		return ret;

	ret = sm5440_refresh_pps(sm, desired_mv, curr_dirty, true);
	if (ret)
		return ret;

	sm->last_pps_req = jiffies;
	ret = sm5440_wait_vbus_settled(sm, sm->target_mv);
	if (ret)
		return ret;

	return sm5440_pump_on(sm);
}

static int sm5440_log_faults(struct sm5440_direct *sm)
{
	static const struct {
		u8 bit;
		bool int3;
		const char *name;
	} faults[] = {
		{ SM5440_INT1_VOUTOVP, false, "VOUT_OVP" },
		{ SM5440_INT1_VBATOVP, false, "VBAT_OVP" },
		{ SM5440_INT3_VBUSOVP, true, "VBUS_OVP" },
		{ SM5440_INT3_VBUSUVLO, true, "VBUS_UVLO" },
		{ SM5440_INT3_THEMSHDN, true, "THERMAL_SHUTDOWN" },
		{ SM5440_INT3_STUP_FAIL, true, "STARTUP_FAIL" },
		{ SM5440_INT3_REVBLK, true, "REVERSE_BLOCKING" },
		{ SM5440_INT3_CFLY_SHORT, true, "FLYING_CAP_SHORT" },
		{ }
	};
	int int1, int3;
	int i;

	/* Read-to-clear: harvest these before the next start wipes them. */
	int1 = i2c_smbus_read_byte_data(sm->client, SM5440_REG_INT1);
	int3 = i2c_smbus_read_byte_data(sm->client, SM5440_REG_INT3);

	dev_warn(sm->dev, "pump off: INT1=%#x INT3=%#x\n", int1, int3);
	for (i = 0; faults[i].name; i++) {
		int reg = faults[i].int3 ? int3 : int1;

		if (reg > 0 && (reg & faults[i].bit))
			dev_warn(sm->dev, "  latched fault: %s\n",
				 faults[i].name);
	}

	return int3;
}

static void sm5440_restore_switching(struct sm5440_direct *sm)
{
	sm5440_update_bits(sm, SM5440_REG_CNTL5,
			   SM5440_CNTL5_OP_MODE_MASK, 0);
	sm5440_update_bits(sm, SM5440_REG_ADCCNTL1,
			   SM5440_ADCCNTL1_ENABLE, 0);
	sm5440_update_bits(sm, SM5440_REG_CNTL1,
			   SM5440_CNTL1_WDT_EN, 0);
	/*
	 * Back to the fixed contract.  If this is the call that keeps failing, the
	 * port is wedged inside TCPM and only a re-plug or reboot clears it -- but
	 * retrying costs nothing and it is the only way out from here.
	 */
	WRITE_ONCE(sm->negotiating, true);
	if (sm5440_psy_retry(sm, POWER_SUPPLY_PROP_ONLINE, 1))
		dev_warn(sm->dev, "failed to restore fixed PD contract\n");
	WRITE_ONCE(sm->negotiating, false);
	if (sm5714_battery_set_direct_charge(false))
		dev_warn(sm->dev, "failed to hand charging back to SM5714\n");
	sm->cur_freq_khz = 0;
	sm->thermal_level = 0;
	sm->cv_low_polls = 0;
	WRITE_ONCE(sm->last_vbus_mv, 0);
	WRITE_ONCE(sm->active, false);
}

static void sm5440_put_power_supply(void *data)
{
	power_supply_put(data);
}

static int sm5440_hw_init(struct sm5440_direct *sm)
{
	int reg;
	int ret;
	int i;

	ret = i2c_smbus_write_byte_data(sm->client, SM5440_REG_CNTL1,
					 SM5440_CNTL1_SW_RESET);
	if (ret)
		return ret;
	for (i = 0; i < 255; i++) {
		usleep_range(1000, 2000);
		reg = i2c_smbus_read_byte_data(sm->client, SM5440_REG_CNTL1);
		if (reg < 0)
			return reg;
		if (!(reg & SM5440_CNTL1_SW_RESET))
			break;
	}
	if (i == 255)
		return -ETIMEDOUT;

#define SM5440_WRITE(_reg, _val) do {					\
	ret = i2c_smbus_write_byte_data(sm->client, (_reg), (_val));	\
	if (ret)							\
		return ret;						\
} while (0)

	SM5440_WRITE(SM5440_REG_CNTL1, SM5440_CNTL1_WDT_30S);
	SM5440_WRITE(SM5440_REG_CNTL2, 0xf2);
	SM5440_WRITE(SM5440_REG_CNTL3, 0xb8);
	SM5440_WRITE(SM5440_REG_CNTL4, 0xff);
	SM5440_WRITE(SM5440_REG_CNTL6, 0x09);
	/* CNTL7 (switching frequency) is programmed per charge current in
	 * sm5440_start(), the way the vendor driver does it. */
	SM5440_WRITE(SM5440_REG_VBUSCNTL, 0x07);
	SM5440_WRITE(SM5440_REG_VBATCNTL,
		     ((SM5440_VBATREG_MV - 3800) * 10) / 125);
	SM5440_WRITE(SM5440_REG_VOUTCNTL, 0x3f);
	SM5440_WRITE(SM5440_REG_IBUSCNTL, SM5440_INITIAL_IBUS_MA / 50);
	SM5440_WRITE(SM5440_REG_PRTNCNTL, 0xfe);
	SM5440_WRITE(SM5440_REG_THEMCNTL1, 0x0c);
	SM5440_WRITE(SM5440_REG_ADCCNTL1,
		     SM5440_ADCCNTL1_AVG_32 |
		     SM5440_ADCCNTL1_CONTINUOUS |
		     SM5440_ADCCNTL1_ENABLE);
	SM5440_WRITE(SM5440_REG_ADCCNTL2, 0xdf);
#undef SM5440_WRITE

	/* Reading the four interrupt latches clears stale bootloader events. */
	for (i = 0; i < 4; i++) {
		ret = i2c_smbus_read_byte_data(sm->client, i);
		if (ret < 0)
			return ret;
	}

	return 0;
}

static int sm5440_start(struct sm5440_direct *sm)
{
	int battery_uv, target_mv, target_ma;
	int ret;

	battery_uv = sm5440_psy_get(sm->battery,
				    POWER_SUPPLY_PROP_VOLTAGE_NOW);
	if (battery_uv < 0)
		return battery_uv;

	/*
	 * Open the SM5714 switching path while VBUS is still at its safe fixed
	 * 9 V contract.  Only then may the direct charger leave that contract
	 * for a programmable one.
	 */
	ret = sm5714_battery_set_direct_charge(true);
	if (ret)
		return ret;

	ret = sm5440_hw_init(sm);
	if (ret)
		goto restore;

	ret = sm5440_negotiate_pps(sm, battery_uv, &target_ma, &target_mv);
	if (ret)
		goto restore;

	ret = sm5440_select_freq(sm, target_ma);
	if (ret)
		goto restore;

	ret = sm5440_set_ibus_limit(sm, target_ma);
	if (ret)
		goto restore;

	ret = sm5440_wait_vbus_settled(sm, target_mv);
	if (ret)
		goto restore;

	/*
	 * Verify that PPS is actually active (ONLINE == 2), not merely
	 * advertised in USB_TYPE: TCPM keeps USB_TYPE == PD_PPS even after a
	 * Soft Reset silently reverts the contract to fixed 9 V/3 A.
	 */
	if (sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_ONLINE) != 2 ||
	    sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_USB_TYPE) !=
	    POWER_SUPPLY_USB_TYPE_PD_PPS) {
		dev_warn(sm->dev,
			 "PPS contract lost before pump start; aborting\n");
		ret = -EAGAIN;
		goto restore;
	}

	ret = sm5440_update_bits(sm, SM5440_REG_CNTL1,
				 SM5440_CNTL1_WDT_EN,
				 SM5440_CNTL1_WDT_EN);
	if (ret)
		goto restore;

	ret = sm5440_pump_on(sm);
	if (ret)
		goto restore;

	WRITE_ONCE(sm->active, true);
	sm->last_active = jiffies;
	sm->last_pps_jiffies = jiffies;
	sm->last_pps_req = jiffies;
	sm->target_mv = target_mv;
	sm->target_ma = target_ma;
	sm->pps_cap_ma = target_ma;
	sm->thermal_level = 0;
	sm->cv_low_polls = 0;
	sm->last_ibus_ma = 0;
	sm->last_vbat_mv = 0;
	dev_info(sm->dev,
		 "direct charge started: PPS %d mV/%d mA, ibus limit %d mA\n",
		 target_mv, target_ma,
		 clamp_val(target_ma + SM5440_IBUS_MARGIN_MA, 0, 6350));
	return 0;

restore:
	sm5440_restore_switching(sm);
	return ret;
}

static int sm5440_cap_limit(struct sm5440_direct *sm)
{
	int thr = sm5440_psy_get(sm->battery,
				 POWER_SUPPLY_PROP_CHARGE_CONTROL_END_THRESHOLD);

	return (thr >= 50 && thr < 90) ? thr : 90;
}

static bool sm5440_eligible(struct sm5440_direct *sm)
{
	int capacity, cap_limit, online, temp, voltage;

	online = sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_ONLINE);
	capacity = sm5440_psy_get(sm->battery, POWER_SUPPLY_PROP_CAPACITY);
	cap_limit = sm5440_cap_limit(sm);
	temp = sm5440_psy_get(sm->battery, POWER_SUPPLY_PROP_TEMP);
	voltage = sm5440_psy_get(sm->battery, POWER_SUPPLY_PROP_VOLTAGE_NOW);

	if (sm->cv_completed) {
		if (capacity >= 0 && capacity < 80 &&
		    voltage >= 0 && voltage < 4250000)
			sm->cv_completed = false;
		else
			return false;
	}

	return online > 0 && sm5440_tcpm_is_pd(sm) &&
	       capacity >= 5 && capacity < cap_limit &&
	       temp >= 100 && temp < 420 &&
	       voltage >= 3500000 && voltage < 4350000;
}

/*
 * A pump that cannot hold is worse than no pump: it hands the pack back to the
 * switching charger and re-negotiates PPS over and over.  Back off exponentially
 * and then stay quiet for a while instead of cycling.
 */
static unsigned long sm5440_backoff(struct sm5440_direct *sm)
{
	if (sm->fails < SM5440_MAX_FAILS)
		sm->fails++;

	if (sm->fails >= SM5440_MAX_FAILS) {
		dev_warn(sm->dev,
			 "direct charging is not holding; retrying in %d s\n",
			 SM5440_QUIET_RETRY_MS / 1000);
		return msecs_to_jiffies(SM5440_QUIET_RETRY_MS);
	}

	return msecs_to_jiffies(min(SM5440_RETRY_MS << sm->fails,
				    SM5440_MAX_RETRY_MS));
}

static void sm5440_hold_clear(struct sm5440_direct *sm, const char *reason)
{
	if (!sm->hold)
		return;

	sm->hold = false;
	sm->hold_clear = reason;
	dev_info(sm->dev, "charge hold cleared: %s\n", reason);
}

/*
 * Cache the inputs the PM notifier needs and expire a hold whose conditions no
 * longer apply.  The notifier itself must never touch i2c.
 */
static void sm5440_hold_update(struct sm5440_direct *sm)
{
	bool in_cc_reset = sm->cc_reset_until &&
			   time_before(jiffies, sm->cc_reset_until);
	int capacity, online;

	online = sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_ONLINE);
	capacity = sm5440_psy_get(sm->battery, POWER_SUPPLY_PROP_CAPACITY);

	sm->cached_online = online;
	sm->cached_capacity = capacity;
	sm->cached_cap_limit = sm5440_cap_limit(sm);
	sm->cached_fast_charge = sm5714_battery_fast_charge_enabled();
	sm->last_poll = jiffies;

	if (online == 0 && !in_cc_reset) {
		if (!sm->offline_since)
			sm->offline_since = jiffies;
		if (time_after_eq(jiffies, sm->offline_since +
				  msecs_to_jiffies(SM5440_AC_OFFLINE_GRACE_MS))) {
			sm->fails = 0;
			sm->pps_notsupp_fails = 0;
			sm->cv_completed = false;
			sm->park_on_refresh = false;
			sm->r_cable_mohm = 0;
			sm->last_active = 0;
			sm->last_pps_jiffies = 0;
			sm->resume_cc_reset_pending = false;
			sm->runtime_cc_reset_done = false;
			WRITE_ONCE(sm->attach_settle_until, 0);
		}
	} else if (online > 0 || in_cc_reset) {
		sm->offline_since = 0;
	}

	if (!sm->hold)
		return;

	if (online < 0 || capacity < 0) {
		if (++sm->bad_polls >= SM5440_MAX_FAILS)
			sm5440_hold_clear(sm, "error");
		return;
	}

	sm->bad_polls = 0;

	if (!online) {
		if (sm->offline_since &&
		    time_after_eq(jiffies, sm->offline_since +
				  msecs_to_jiffies(SM5440_AC_OFFLINE_GRACE_MS)))
			sm5440_hold_clear(sm, "ac");
	} else if (capacity >= sm->cached_cap_limit) {
		sm5440_hold_clear(sm, "cap");
	} else if (!sm->cached_fast_charge) {
		sm5440_hold_clear(sm, "fast");
	} else if (time_after_eq(jiffies, sm->hold_deadline)) {
		sm5440_hold_clear(sm, "timeout");
	} else if (!sm->active && !sm->last_active &&
		   (!sm->resume_until || time_after_eq(jiffies, sm->resume_until)) &&
		   (!sm->cc_reset_until || time_after_eq(jiffies, sm->cc_reset_until)) &&
		   time_after_eq(jiffies, sm->hold_since +
				 msecs_to_jiffies(SM5440_HOLD_NOPPS_MS))) {
		sm5440_hold_clear(sm, "nopps");
	}
}

static bool sm5440_hold_blocks_suspend(struct sm5440_direct *sm)
{
	bool in_settle = (sm->resume_until &&
			  time_before(jiffies, sm->resume_until)) ||
			 (sm->cc_reset_until &&
			  time_before(jiffies, sm->cc_reset_until));

	if (!sm->hold || sm->bad_polls >= SM5440_MAX_FAILS)
		return false;
	if (time_after(jiffies, sm->last_poll +
		       msecs_to_jiffies(SM5440_HOLD_STALE_MS)))
		return false;
	if (time_after_eq(jiffies, sm->hold_deadline))
		return false;
	if ((sm->cached_online <= 0 && !in_settle) || sm->cached_capacity < 0 ||
	    sm->cached_capacity >= (sm->cached_cap_limit ?: 90) ||
	    !sm->cached_fast_charge)
		return false;
	/*
	 * Give the pump a moment to start (including post-resume settle and
	 * one optional CC reset) before pinning the system, while still letting
	 * non-PPS chargers suspend once the grace window passes.
	 */
	if (!sm->active && !in_settle &&
	    time_after(jiffies, sm->hold_since +
		       msecs_to_jiffies(SM5440_HOLD_START_GRACE_MS)) &&
	    (!sm->last_active ||
	     time_after(jiffies, sm->last_active + msecs_to_jiffies(15000))))
		return false;

	return true;
}

static void sm5440_work(struct work_struct *work)
{
	struct sm5440_direct *sm =
		container_of(to_delayed_work(work), struct sm5440_direct, work);
	unsigned long delay = msecs_to_jiffies(SM5440_POLL_MS);
	int capacity, die_temp, ibus, op_mode, pack_temp, status3;
	int vbat, vbus;
	bool idle_offline = false;
	int ret;

	mutex_lock(&sm->lock);
	if (READ_ONCE(sm->reattach_reset)) {
		WRITE_ONCE(sm->reattach_reset, false);
		sm->fails = 0;
		sm->pps_notsupp_fails = 0;
		sm->cv_completed = false;
		sm->park_on_refresh = false;
		sm->r_cable_mohm = 0;
		sm->last_active = 0;
		sm->resume_cc_reset_pending = false;
	}

	sm5440_hold_update(sm);

	if (!sm->active) {
		/*
		 * Opt-in: the SM5714 switching charger owns the pack on the fixed
		 * 9 V contract until fast charging is switched on.
		 */
		if (!sm5714_battery_fast_charge_enabled()) {
			if (sm->cached_online <= 0 && !sm->hold &&
			    sm->offline_since &&
			    time_after_eq(jiffies, sm->offline_since +
					  msecs_to_jiffies(SM5440_AC_OFFLINE_GRACE_MS)) &&
			    !sm->resume_until && !sm->cc_reset_until)
				idle_offline = true;
			delay = msecs_to_jiffies(SM5440_RETRY_MS);
			goto out;
		}
		if (!sm5440_eligible(sm)) {
			if (sm->cached_online <= 0 && !sm->hold &&
			    sm->offline_since &&
			    time_after_eq(jiffies, sm->offline_since +
					  msecs_to_jiffies(SM5440_AC_OFFLINE_GRACE_MS)) &&
			    !sm->resume_until && !sm->cc_reset_until)
				idle_offline = true;
			delay = msecs_to_jiffies(SM5440_RETRY_MS);
			goto out;
		}
		if (sm->resume_until && time_before(jiffies, sm->resume_until)) {
			delay = msecs_to_jiffies(SM5440_POLL_MS);
			goto out;
		}
		sm->resume_until = 0;
		{
			unsigned long settle_until =
				READ_ONCE(sm->attach_settle_until);

			if (settle_until && time_before(jiffies, settle_until)) {
				delay = min_t(unsigned long,
					      settle_until - jiffies + 1,
					      msecs_to_jiffies(SM5440_POLL_MS));
				goto out;
			}
			WRITE_ONCE(sm->attach_settle_until, 0);
		}
		ret = sm5440_start(sm);
		if (ret) {
			dev_warn(sm->dev, "direct-charge start failed: %d\n", ret);
			if (ret == -EOPNOTSUPP &&
			    (sm->resume_cc_reset_pending ||
			     ((sm->last_pps_jiffies ||
			       sm5440_psy_get(sm->tcpm,
					      POWER_SUPPLY_PROP_USB_TYPE) ==
			       POWER_SUPPLY_USB_TYPE_PD_PPS) &&
			      !sm->runtime_cc_reset_done))) {
				bool from_resume;

				/*
				 * TCPM can transiently answer -EOPNOTSUPP right
				 * after SNK_READY/VDM discovery, resume, or a
				 * cold boot where ABL left the adapter's PD
				 * state machine wedged; retry before issuing
				 * one CC source reset.
				 */
				if (++sm->pps_notsupp_fails < 3) {
					delay = msecs_to_jiffies(2000);
					goto out;
				}
				from_resume = sm->resume_cc_reset_pending;

				sm->pps_notsupp_fails = 0;
				sm->resume_cc_reset_pending = false;
				if (!from_resume)
					sm->runtime_cc_reset_done = true;
				if (!sm5714_usbpd_reset_cc_source()) {
					dev_info(sm->dev,
						 "PPS unsupported %s; triggered CC reset to re-negotiate PD\n",
						 from_resume ?
						 "after resume" :
						 (sm->last_pps_jiffies ?
						  "after active PPS session" :
						  "on initial PPS attach"));
					sm->cc_reset_until =
						jiffies + msecs_to_jiffies(6000);
					sm->resume_until =
						jiffies + msecs_to_jiffies(SM5440_RESUME_DELAY_MS);
					sm->fails = 0;
					delay = msecs_to_jiffies(SM5440_POLL_MS);
					goto out;
				}
			} else if (ret != -EOPNOTSUPP) {
				sm->pps_notsupp_fails = 0;
			}
			delay = sm5440_backoff(sm);
			goto out;
		}
		sm->fails = 0;
		sm->pps_notsupp_fails = 0;
		sm->resume_cc_reset_pending = false;
		sm->cc_reset_until = 0;
		goto out;
	}

	/* The switch can go off while the pump runs: hand the pack back. */
	if (!sm5714_battery_fast_charge_enabled()) {
		sm5440_log_faults(sm);
		sm5440_restore_switching(sm);
		dev_info(sm->dev,
			 "fast charging off: back to the fixed contract\n");
		delay = msecs_to_jiffies(SM5440_RETRY_MS);
		goto out;
	}

	capacity = sm5440_psy_get(sm->battery, POWER_SUPPLY_PROP_CAPACITY);
	pack_temp = sm5440_psy_get(sm->battery, POWER_SUPPLY_PROP_TEMP);
	op_mode = i2c_smbus_read_byte_data(sm->client, SM5440_REG_CNTL5);
	status3 = i2c_smbus_read_byte_data(sm->client, SM5440_REG_STATUS3);
	vbus = sm5440_adc_vbus_mv(sm);
	ibus = sm5440_adc_ibus_ma(sm);
	vbat = sm5440_adc_vbat_mv(sm);
	die_temp = sm5440_adc_die_temp(sm);

	if (vbus > 0 && ibus >= 0 && vbat > 0 && die_temp >= 0) {
		WRITE_ONCE(sm->last_vbus_mv, vbus);
		WRITE_ONCE(sm->last_ibus_ma, ibus);
		WRITE_ONCE(sm->last_vbat_mv, vbat);
		WRITE_ONCE(sm->last_die_temp, die_temp);
	}

	if (capacity < 0 || pack_temp < 0 || op_mode < 0 || status3 < 0 ||
	    vbus < 0 || ibus < 0 || vbat < 0 || die_temp < 0 ||
	    capacity >= sm->cached_cap_limit || pack_temp >= 450 ||
	    !(op_mode & SM5440_CNTL5_CHG_ON) ||
	    !(status3 & SM5440_STATUS3_VBUSPOK) ||
	    vbus > 10850 || vbat > 4450 || die_temp >= 1100) {
		dev_warn(sm->dev,
			 "stopping direct charge: cap=%d temp=%d mode=%#x "
			 "st3=%#x vbus=%d ibus=%d vbat=%d die=%d\n",
			 capacity, pack_temp, op_mode, status3,
			 vbus, ibus, vbat, die_temp);
		sm5440_log_faults(sm);
		sm5440_restore_switching(sm);
		delay = sm5440_backoff(sm);
		goto out;
	}

	/*
	 * Graceful CV taper exit: once the cell sits near SM5440_CV_VBAT_MV
	 * and bus current has tapered below SM5440_CV_EXIT_MA for several
	 * consecutive polls, hand off cleanly to SM5714 without counting a
	 * fault or bouncing back into direct charge.
	 */
	if (vbat >= SM5440_CV_VBAT_MV - 20 && ibus > 0 &&
	    ibus < SM5440_CV_EXIT_MA) {
		if (++sm->cv_low_polls >= SM5440_CV_EXIT_POLLS) {
			dev_info(sm->dev,
				 "direct charge CV taper complete (vbat=%dmV ibus=%dmA cap=%d%%)\n",
				 vbat, ibus, capacity);
			sm->cv_completed = true;
			sm5440_restore_switching(sm);
			delay = msecs_to_jiffies(SM5440_RETRY_MS);
			goto out;
		}
	} else {
		sm->cv_low_polls = 0;
	}

	/* Step switching frequency dynamically with measured bus current. */
	sm5440_update_freq(sm, ibus);
	sm5440_update_cable_resistance(sm, vbus, ibus);

	/*
	 * Thermal step-down inside the 2:1 pump keeps conversion efficiency
	 * high (~96-98%) instead of dumping heat into the switching charger.
	 */
	{
		int desired_ma = sm5440_thermal_target_ma(sm, pack_temp,
							  die_temp);
		bool curr_dirty = desired_ma != sm->target_ma;
		bool park = !live_pps_refresh || sm->park_on_refresh;
		bool need_keepalive = time_after_eq(
			jiffies,
			sm->last_pps_req + msecs_to_jiffies(SM5440_REFRESH_MS));
		int desired_mv = sm->target_mv;

		if (curr_dirty) {
			int cur_ret = sm5440_set_ibus_limit(sm, desired_ma);

			if (cur_ret) {
				dev_warn(sm->dev,
					 "failed to update ibus limit to %dmA: %d\n",
					 desired_ma, cur_ret);
				sm5440_restore_switching(sm);
				delay = sm5440_backoff(sm);
				goto out;
			}
			sm->target_ma = desired_ma;
		}

		if (!park)
			desired_mv = sm5440_compute_live_target_mv(sm, vbus,
								   ibus, vbat);

		if (need_keepalive || curr_dirty ||
		    (!park && abs(desired_mv - sm->target_mv) >=
			      SM5440_PPS_V_STEP_MV)) {
			ret = sm5440_renegotiate_pps(sm, desired_mv,
						     curr_dirty);
			if (ret) {
				sm5440_log_faults(sm);
				dev_warn(sm->dev, "failed to refresh PPS: %d\n",
					 ret);
				sm5440_restore_switching(sm);
				delay = sm5440_backoff(sm);
				goto out;
			}
		}
	}

	/* Rewriting CNTL1 services the hardware watchdog. */
	ret = sm5440_update_bits(sm, SM5440_REG_CNTL1,
				 SM5440_CNTL1_WDT_EN,
				 SM5440_CNTL1_WDT_EN);
	if (ret) {
		sm5440_restore_switching(sm);
		delay = sm5440_backoff(sm);
		goto out;
	}

	/* A complete, healthy poll: forget earlier failures. */
	sm->fails = 0;
	sm->last_ibus_ma = ibus;
	sm->last_vbat_mv = vbat;
	sm->last_active = jiffies;
	sm->last_pps_jiffies = jiffies;

	dev_info_ratelimited(sm->dev,
			     "direct: pack=%d.%dC vbus=%dmV ibus=%dmA/%dmA "
			     "vbat=%dmV die=%d.%dC freq=%dkHz\n",
			     pack_temp / 10, abs(pack_temp % 10),
			     vbus, ibus, sm->target_ma, vbat,
			     die_temp / 10, abs(die_temp % 10),
			     sm->cur_freq_khz);
out:
	/*
	 * A fresh hold should start the pump promptly, but a charger that keeps
	 * failing must retain its normal backoff instead of polling every second
	 * for the whole hold window.
	 */
	if (sm->hold && sm->fails < SM5440_MAX_FAILS &&
	    delay > msecs_to_jiffies(SM5440_POLL_MS) &&
	    time_before(jiffies,
			sm->hold_since + msecs_to_jiffies(10000)))
		delay = msecs_to_jiffies(SM5440_POLL_MS);

	/* The PM notifier owns rescheduling while the system is suspending. */
	if (!READ_ONCE(sm->suspending) && !idle_offline)
		schedule_delayed_work(&sm->work, delay);
	mutex_unlock(&sm->lock);
}

static void sm5440_psy_event_work(struct work_struct *work)
{
	struct sm5440_direct *sm =
		container_of(work, struct sm5440_direct, psy_event_work);
	int online;

	if (READ_ONCE(sm->suspending) || READ_ONCE(sm->negotiating))
		return;

	online = sm5440_psy_get(sm->tcpm, POWER_SUPPLY_PROP_ONLINE);
	if (online < 0)
		return;

	if (online == 0) {
		if (READ_ONCE(sm->cached_online) > 0 ||
		    READ_ONCE(sm->fails) > 0 || READ_ONCE(sm->active))
			mod_delayed_work(system_dfl_wq, &sm->work,
					 msecs_to_jiffies(100));
		return;
	}

	/*
	 * Charger attached or PD contract updated: debounce until the initial
	 * fixed-PD negotiation (5 V -> 9 V, cable discovery, any multi-port
	 * Source_Capabilities rebroadcast) has stayed quiet before requesting
	 * PPS, avoiding protocol collisions that can push adapters to drop
	 * PPS APDOs.
	 */
	if (!READ_ONCE(sm->active) &&
	    (READ_ONCE(sm->cached_online) <= 0 || READ_ONCE(sm->fails) == 0)) {
		if (READ_ONCE(sm->cached_online) <= 0)
			WRITE_ONCE(sm->reattach_reset, true);
		if (!sm5440_tcpm_is_pd(sm))
			return;
		WRITE_ONCE(sm->attach_settle_until,
			   jiffies + msecs_to_jiffies(SM5440_ATTACH_SETTLE_MS));
		mod_delayed_work(system_dfl_wq, &sm->work,
				 msecs_to_jiffies(SM5440_ATTACH_SETTLE_MS));
	}
}

static int sm5440_psy_notify(struct notifier_block *nb, unsigned long event,
			     void *data)
{
	struct sm5440_direct *sm = container_of(nb, struct sm5440_direct, psy_nb);
	struct power_supply *psy = data;

	if (event != PSY_EVENT_PROP_CHANGED || psy != sm->tcpm)
		return NOTIFY_OK;

	if (!READ_ONCE(sm->suspending) && !READ_ONCE(sm->negotiating))
		schedule_work(&sm->psy_event_work);

	return NOTIFY_OK;
}

static void sm5440_unregister_psy_nb(void *data)
{
	struct sm5440_direct *sm = data;

	power_supply_unreg_notifier(&sm->psy_nb);
	cancel_work_sync(&sm->psy_event_work);
}

static void sm5440_cancel_work(void *data)
{
	struct sm5440_direct *sm = data;

	cancel_delayed_work_sync(&sm->work);
	if (sm->active)
		sm5440_restore_switching(sm);
}

static void sm5440_unregister_pm(void *data)
{
	struct sm5440_direct *sm = data;

	unregister_pm_notifier(&sm->pm_nb);
}

/*
 * The i2c adapter this charger sits on is suspended with the system, so the poll
 * must neither run nor be scheduled once the tablet is going down: a poll during
 * suspend trips the i2c core's "Transfer while suspended" warning, and a pump
 * left running would lose its PPS contract anyway because nothing refreshes it
 * while the bus is gone.  Park the pump, hand the pack back to the switching
 * charger, and start polling again after resume.
 */
static int sm5440_pm_notify(struct notifier_block *nb, unsigned long action,
			    void *data)
{
	struct sm5440_direct *sm = container_of(nb, struct sm5440_direct, pm_nb);

	switch (action) {
	case PM_SUSPEND_PREPARE:
		if (sm5440_hold_blocks_suspend(sm)) {
			dev_info_ratelimited(sm->dev,
					     "charge hold: blocking suspend (online=%d cap=%d)\n",
					     sm->cached_online,
					     sm->cached_capacity);
			return NOTIFY_BAD;
		}
		WRITE_ONCE(sm->suspending, true);
		cancel_work_sync(&sm->psy_event_work);
		cancel_delayed_work_sync(&sm->work);
		mutex_lock(&sm->lock);
		if (sm->active) {
			sm5440_pump_off(sm);
			sm5440_restore_switching(sm);
			dev_info(sm->dev,
				 "system suspending: back to the fixed contract\n");
		}
		mutex_unlock(&sm->lock);
		break;
	case PM_POST_SUSPEND:
		mutex_lock(&sm->lock);
		WRITE_ONCE(sm->suspending, false);
		sm->resume_until = jiffies +
				   msecs_to_jiffies(SM5440_RESUME_DELAY_MS);
		sm->resume_cc_reset_pending = true;
		sm->pps_notsupp_fails = 0;
		sm->cc_reset_until = 0;
		sm->offline_since = 0;
		sm->fails = 0;
		schedule_delayed_work(&sm->work,
				      msecs_to_jiffies(SM5440_POLL_MS));
		mutex_unlock(&sm->lock);
		break;
	}

	return NOTIFY_DONE;
}

static umode_t sm5440_hwmon_is_visible(const void *data,
				       enum hwmon_sensor_types type,
				       u32 attr, int channel)
{
	switch (type) {
	case hwmon_temp:
		if (channel == 0 && (attr == hwmon_temp_input ||
				     attr == hwmon_temp_label))
			return 0444;
		break;
	case hwmon_in:
		if ((channel == 0 || channel == 1) &&
		    (attr == hwmon_in_input || attr == hwmon_in_label))
			return 0444;
		break;
	case hwmon_curr:
		if (channel == 0 && (attr == hwmon_curr_input ||
				     attr == hwmon_curr_label))
			return 0444;
		break;
	default:
		break;
	}
	return 0;
}

static int sm5440_hwmon_read(struct device *dev, enum hwmon_sensor_types type,
			     u32 attr, int channel, long *val)
{
	struct sm5440_direct *sm = dev_get_drvdata(dev);

	if (!READ_ONCE(sm->active) || READ_ONCE(sm->last_vbus_mv) <= 0)
		return -ENODATA;

	switch (type) {
	case hwmon_temp:
		if (channel == 0 && attr == hwmon_temp_input) {
			*val = (long)READ_ONCE(sm->last_die_temp) * 100;
			return 0;
		}
		break;
	case hwmon_in:
		if (attr == hwmon_in_input) {
			if (channel == 0) {
				*val = READ_ONCE(sm->last_vbus_mv);
				return 0;
			}
			if (channel == 1) {
				*val = READ_ONCE(sm->last_vbat_mv);
				return 0;
			}
		}
		break;
	case hwmon_curr:
		if (channel == 0 && attr == hwmon_curr_input) {
			*val = READ_ONCE(sm->last_ibus_ma);
			return 0;
		}
		break;
	default:
		break;
	}

	return -EOPNOTSUPP;
}

static int sm5440_hwmon_read_string(struct device *dev,
				    enum hwmon_sensor_types type,
				    u32 attr, int channel, const char **str)
{
	switch (type) {
	case hwmon_temp:
		if (channel == 0 && attr == hwmon_temp_label) {
			*str = "die_temp";
			return 0;
		}
		break;
	case hwmon_in:
		if (attr == hwmon_in_label) {
			if (channel == 0) {
				*str = "vbus";
				return 0;
			}
			if (channel == 1) {
				*str = "vbat";
				return 0;
			}
		}
		break;
	case hwmon_curr:
		if (channel == 0 && attr == hwmon_curr_label) {
			*str = "ibus";
			return 0;
		}
		break;
	default:
		break;
	}

	return -EOPNOTSUPP;
}

static const struct hwmon_channel_info * const sm5440_hwmon_info[] = {
	HWMON_CHANNEL_INFO(temp, HWMON_T_INPUT | HWMON_T_LABEL),
	HWMON_CHANNEL_INFO(in, HWMON_I_INPUT | HWMON_I_LABEL,
			   HWMON_I_INPUT | HWMON_I_LABEL),
	HWMON_CHANNEL_INFO(curr, HWMON_C_INPUT | HWMON_C_LABEL),
	NULL
};

static const struct hwmon_ops sm5440_hwmon_ops = {
	.is_visible = sm5440_hwmon_is_visible,
	.read = sm5440_hwmon_read,
	.read_string = sm5440_hwmon_read_string,
};

static const struct hwmon_chip_info sm5440_hwmon_chip_info = {
	.ops = &sm5440_hwmon_ops,
	.info = sm5440_hwmon_info,
};

static int sm5440_probe(struct i2c_client *client)
{
	struct sm5440_direct *sm;
	int id;
	int ret;

	if (!i2c_check_functionality(client->adapter,
				     I2C_FUNC_SMBUS_BYTE_DATA))
		return -EOPNOTSUPP;

	sm = devm_kzalloc(&client->dev, sizeof(*sm), GFP_KERNEL);
	if (!sm)
		return -ENOMEM;
	sm->dev = &client->dev;
	sm->client = client;
	mutex_init(&sm->lock);
	i2c_set_clientdata(client, sm);

	id = i2c_smbus_read_byte_data(client, SM5440_REG_DEVICEID);
	if (id < 0)
		return dev_err_probe(sm->dev, id, "cannot read device ID\n");
	if ((id & 0x0f) != 1)
		return dev_err_probe(sm->dev, -ENODEV,
				     "unexpected device ID %#x\n", id);

	sm->tcpm = devm_power_supply_get_by_reference(sm->dev,
						      "tcpm-power-supply");
	if (IS_ERR(sm->tcpm))
		return dev_err_probe(sm->dev, PTR_ERR(sm->tcpm),
				     "cannot get TCPM power supply\n");
	if (!sm->tcpm)
		return dev_err_probe(sm->dev, -EPROBE_DEFER,
				     "TCPM power supply is not ready\n");

	sm->battery = power_supply_get_by_name("sm5714-battery");
	if (!sm->battery)
		return dev_err_probe(sm->dev, -EPROBE_DEFER,
				     "battery power supply is not ready\n");
	ret = devm_add_action_or_reset(sm->dev, sm5440_put_power_supply,
				       sm->battery);
	if (ret)
		return ret;

	INIT_DELAYED_WORK(&sm->work, sm5440_work);
	INIT_WORK(&sm->psy_event_work, sm5440_psy_event_work);
	ret = devm_add_action_or_reset(sm->dev, sm5440_cancel_work, sm);
	if (ret)
		return ret;

	sm->pm_nb.notifier_call = sm5440_pm_notify;
	ret = register_pm_notifier(&sm->pm_nb);
	if (ret)
		return dev_err_probe(sm->dev, ret,
				     "cannot register the PM notifier\n");
	ret = devm_add_action_or_reset(sm->dev, sm5440_unregister_pm, sm);
	if (ret)
		return ret;

	sm->psy_nb.notifier_call = sm5440_psy_notify;
	ret = power_supply_reg_notifier(&sm->psy_nb);
	if (ret)
		return dev_err_probe(sm->dev, ret,
				     "cannot register the power_supply notifier\n");
	ret = devm_add_action_or_reset(sm->dev, sm5440_unregister_psy_nb, sm);
	if (ret)
		return ret;

	if (IS_REACHABLE(CONFIG_HWMON)) {
		struct device *hwmon_dev;

		hwmon_dev = devm_hwmon_device_register_with_info(
			sm->dev, "sm5440_direct", sm,
			&sm5440_hwmon_chip_info, NULL);
		if (IS_ERR(hwmon_dev))
			dev_warn(sm->dev, "failed to register hwmon: %ld\n",
				 PTR_ERR(hwmon_dev));
	}

	schedule_delayed_work(&sm->work, msecs_to_jiffies(2000));

	dev_info(sm->dev,
		 "SM5440 direct charger device ID %#x, fast charging %s (cap %u mA)\n",
		 id, sm5714_battery_fast_charge_enabled() ? "on" : "off",
		 max_pps_ma);
	return 0;
}

static ssize_t charge_hold_show(struct device *dev,
				struct device_attribute *attr, char *buf)
{
	struct sm5440_direct *sm = dev_get_drvdata(dev);

	if (!sm)
		return -ENODEV;

	return sysfs_emit(buf, "%d\n", sm->hold ? 1 : 0);
}

static ssize_t charge_hold_store(struct device *dev,
				 struct device_attribute *attr,
				 const char *buf, size_t count)
{
	struct sm5440_direct *sm = dev_get_drvdata(dev);
	bool enable;
	int ret;

	if (!sm)
		return -ENODEV;

	ret = kstrtobool(buf, &enable);
	if (ret)
		return ret;

	if (!enable) {
		mutex_lock(&sm->lock);
		sm5440_hold_clear(sm, "user");
		mutex_unlock(&sm->lock);
		return count;
	}

	mutex_lock(&sm->lock);
	if (READ_ONCE(sm->suspending)) {
		mutex_unlock(&sm->lock);
		return -EBUSY;
	}
	sm->hold = true;
	sm->hold_since = jiffies;
	sm->hold_deadline = jiffies + msecs_to_jiffies(SM5440_HOLD_MAX_MS);
	sm->bad_polls = 0;
	sm->hold_clear = NULL;
	sm5440_hold_update(sm);
	if (sm->hold)
		mod_delayed_work(system_dfl_wq, &sm->work, 0);
	mutex_unlock(&sm->lock);

	return count;
}
static DEVICE_ATTR_RW(charge_hold);

static ssize_t charge_hold_status_show(struct device *dev,
				       struct device_attribute *attr, char *buf)
{
	struct sm5440_direct *sm = dev_get_drvdata(dev);

	if (!sm)
		return -ENODEV;

	if (sm->hold)
		return sysfs_emit(buf, "engaged online=%d cap=%d fast=%d\n",
				  sm->cached_online, sm->cached_capacity,
				  sm->cached_fast_charge);

	return sysfs_emit(buf, "idle cleared=%s online=%d cap=%d fast=%d\n",
			  sm->hold_clear ? sm->hold_clear : "none",
			  sm->cached_online, sm->cached_capacity,
			  sm->cached_fast_charge);
}
static DEVICE_ATTR_RO(charge_hold_status);

static struct attribute *sm5440_attrs[] = {
	&dev_attr_charge_hold.attr,
	&dev_attr_charge_hold_status.attr,
	NULL,
};
ATTRIBUTE_GROUPS(sm5440);

static const struct of_device_id sm5440_of_match[] = {
	{ .compatible = "siliconmitus,sm5440" },
	{ }
};
MODULE_DEVICE_TABLE(of, sm5440_of_match);

static void sm5440_shutdown(struct i2c_client *client)
{
	struct sm5440_direct *sm = i2c_get_clientdata(client);

	if (!sm)
		return;
	WRITE_ONCE(sm->suspending, true);
	cancel_work_sync(&sm->psy_event_work);
	cancel_delayed_work_sync(&sm->work);
	mutex_lock(&sm->lock);
	if (sm->active) {
		sm5440_pump_off(sm);
		sm5440_restore_switching(sm);
	}
	mutex_unlock(&sm->lock);
}

static struct i2c_driver sm5440_driver = {
	.driver = {
		.name = "sm5440-direct",
		.of_match_table = sm5440_of_match,
		.dev_groups = sm5440_groups,
	},
	.probe = sm5440_probe,
	.shutdown = sm5440_shutdown,
};
module_i2c_driver(sm5440_driver);

MODULE_DESCRIPTION("Silicon Mitus SM5440 direct charger for Samsung SM-X710");
MODULE_LICENSE("GPL");
