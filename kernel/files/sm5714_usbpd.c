// SPDX-License-Identifier: GPL-2.0-only
/*
 * Silicon Mitus SM5714 USB Type-C / USB-PD controller.
 *
 * This is a clean TCPM transport driver based on the register-level behaviour
 * documented by Samsung's GPL downstream driver.  The policy engine remains
 * Linux TCPM; none of Samsung's private notifier, battery or altmode framework
 * is copied here.
 */

#include <linux/bitops.h>
#include <linux/delay.h>
#include <linux/gpio/consumer.h>
#include <linux/i2c.h>
#include <linux/interrupt.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/pm.h>
#include <linux/regmap.h>
#include <linux/usb/pd.h>
#include <linux/usb/tcpm.h>
#include <linux/workqueue.h>

#define SM5714_REG_INT1			0x01
#define SM5714_REG_MASK1		0x06
#define SM5714_REG_STATUS1		0x0b
#define  SM5714_INT1_VBUS_POK		BIT(0)
#define  SM5714_INT1_ATTACH		BIT(3)
#define  SM5714_INT1_DETACH		BIT(4)
#define  SM5714_INT2_SRC_ADV		BIT(4)
#define  SM5714_INT2_VBUS_0V		BIT(5)
#define  SM5714_INT4_RX_DONE		BIT(0)
#define  SM5714_INT4_TX_DONE		BIT(1)
#define  SM5714_INT4_TX_SOP_ERR	BIT(2)
#define  SM5714_INT4_PRL_RST_DONE	BIT(4)
#define  SM5714_INT4_HRST_RX		BIT(5)
#define  SM5714_INT4_HCRST_DONE	BIT(6)
#define  SM5714_INT4_TX_DISCARD	BIT(7)

#define SM5714_REG_CORR_CNTL4		0x23
#define SM5714_REG_CORR_CNTL5		0x24
#define SM5714_REG_CC_STATUS		0x28
#define  SM5714_CC_ATTACH_MASK		GENMASK(2, 0)
#define  SM5714_CC_ATTACH_SOURCE	1
#define  SM5714_CC_ATTACH_SINK		2
#define  SM5714_CC_ATTACH_AUDIO	3
#define  SM5714_CC_RP_MASK		GENMASK(4, 3)
#define  SM5714_CC_FLIPPED		BIT(5)
#define  SM5714_CC_POWERED_CABLE	BIT(6)
#define SM5714_REG_CC_CNTL1		0x29
#define SM5714_REG_CC_CNTL3		0x2b
#define SM5714_REG_CC_CNTL5		0x2d
#define SM5714_REG_CC_CNTL7		0x2f
#define SM5714_REG_PD_CNTL1		0x38
#define SM5714_REG_PD_CNTL2		0x39
#define SM5714_REG_PD_CNTL4		0x3b
#define  SM5714_PD_HARD_RESET		BIT(2)
#define SM5714_REG_RX_SRC		0x41
#define SM5714_REG_RX_HEADER		0x42
#define SM5714_REG_RX_PAYLOAD		0x44
#define SM5714_REG_RX_BUF		0x5e
#define SM5714_REG_RX_BUF_ST		0x5f
#define SM5714_REG_TX_HEADER		0x60
#define SM5714_REG_TX_PAYLOAD		0x62
#define SM5714_REG_TX_REQ		0x7e
#define SM5714_REG_PD_STATE3		0xd8

/* Implemented by the companion charger/fuel-gauge driver on this board. */
int sm5714_battery_set_pd_contract(unsigned int mv, unsigned int ma);
int sm5714_battery_set_otg(bool active);
bool sm5714_battery_is_otg_active(void);

static DEFINE_MUTEX(sm5714_usbpd_inst_lock);
static struct sm5714_usbpd *sm5714_usbpd_inst;

struct sm5714_usbpd {
	struct device *dev;
	struct regmap *regmap;
	struct mutex lock;
	spinlock_t irq_lock;
	struct tcpc_dev tcpc;
	struct tcpm_port *port;
	struct fwnode_handle *connector;
	struct delayed_work cc_resync_work;
	struct delayed_work otg_det_work;
	struct delayed_work irq_retry_work;
	struct gpio_desc *otg_det_gpio;
	int irq;
	bool irq_masked;
	bool wake_armed;
	bool removing;
	bool quiet;
	bool suspended;
	bool pending_init;
	int cached_vbus;
	int cached_current_limit;
	enum typec_cc_status cached_cc1;
	enum typec_cc_status cached_cc2;
	enum typec_cc_polarity polarity;
	bool pr_swap_src_to_snk;
	bool pr_swap_snk_to_src;
	bool retained_sink_dfp;
	bool retained_dock_reset;
	bool cc_reset_recovery_pending;
	unsigned int negotiated_mv;
	unsigned int negotiated_ma;
};

static const struct regmap_config sm5714_usbpd_regmap_config = {
	.reg_bits = 8,
	.val_bits = 8,
	.max_register = 0xff,
	.cache_type = REGCACHE_NONE,
};

static inline struct sm5714_usbpd *tcpc_to_sm5714(struct tcpc_dev *tcpc)
{
	return container_of(tcpc, struct sm5714_usbpd, tcpc);
}

static int sm5714_usbpd_set_cc_hold(struct sm5714_usbpd *sm, u8 hold)
{
	return regmap_update_bits(sm->regmap, SM5714_REG_CC_CNTL3,
				  GENMASK(5, 4), hold);
}

/*
 * Flush the SM5714 RX buffer and reset its hardware PD protocol layer.
 * Caller must hold sm->lock.
 */
static int sm5714_usbpd_protocol_layer_reset(struct sm5714_usbpd *sm)
{
	int ret;

	ret = regmap_write(sm->regmap, SM5714_REG_RX_BUF_ST, 0x10);
	if (ret)
		return ret;

	return regmap_write(sm->regmap, SM5714_REG_PD_CNTL4, 0x01);
}

static void sm5714_usbpd_cc_resync_work(struct work_struct *work)
{
	struct sm5714_usbpd *sm =
		container_of(to_delayed_work(work), struct sm5714_usbpd,
			     cc_resync_work);
	unsigned int cc;

	if (IS_ERR_OR_NULL(sm->port) || sm->removing || sm->suspended ||
	    sm->quiet)
		return;

	if (!regmap_read(sm->regmap, SM5714_REG_CC_STATUS, &cc)) {
		bool recovery;

		dev_info(sm->dev, "resynchronizing TCPM, CC status 0x%02x\n",
			 cc);
		mutex_lock(&sm->lock);
		recovery = sm->cc_reset_recovery_pending;
		sm->cc_reset_recovery_pending = false;
		if (recovery && !cc && !READ_ONCE(sm->removing) &&
		    !READ_ONCE(sm->suspended) && !READ_ONCE(sm->quiet)) {
			dev_warn(sm->dev,
				 "CC status stuck at 0x00 after CC reset; kickstarting Sink->DRP\n");
			regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, 0x45);
			regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x82);
			msleep(100);
			if (regmap_read(sm->regmap, SM5714_REG_CC_STATUS,
					&cc) ||
			    (cc & SM5714_CC_ATTACH_MASK) !=
			    SM5714_CC_ATTACH_SOURCE) {
				if (regmap_write(sm->regmap,
						 SM5714_REG_CC_CNTL1, 0x40) ||
				    regmap_write(sm->regmap,
						 SM5714_REG_CC_CNTL3, 0x80))
					dev_warn(sm->dev,
						 "failed to restore DRP after kickstart\n");
			}
		}
		mutex_unlock(&sm->lock);
	}
	if (READ_ONCE(sm->removing) || READ_ONCE(sm->suspended) ||
	    READ_ONCE(sm->quiet))
		return;
	tcpm_cc_change(sm->port);
	tcpm_vbus_change(sm->port);
}

static void sm5714_usbpd_otg_det_work(struct work_struct *work)
{
	struct sm5714_usbpd *sm =
		container_of(to_delayed_work(work), struct sm5714_usbpd,
			     otg_det_work);

	gpiod_set_value_cansleep(sm->otg_det_gpio, 0);
}

static int sm5714_usbpd_hw_init(struct sm5714_usbpd *sm)
{
	unsigned int state3;
	u8 pending[5];
	static const u8 masks[5] = {
		0xe6, /* VBUS valid, attach and detach */
		0xcf, /* advertised current and VBUS 0 V */
		0xff,
		0x08, /* all PD transport events; bit 3 is unused */
		0xff,
	};
	int ret;

	mutex_lock(&sm->lock);

	/* Match the non-water-detection part of Samsung's register init. */
	ret = regmap_write(sm->regmap, SM5714_REG_CORR_CNTL5, 0x00);
	if (ret)
		goto out;
	ret = regmap_write(sm->regmap, SM5714_REG_CORR_CNTL4, 0x00);
	if (ret)
		goto out;
	ret = regmap_read(sm->regmap, SM5714_REG_PD_STATE3, &state3);
	if (ret)
		goto out;
	/*
	 * The controller and a powered partner can both retain PD state across
	 * an AP reboot.  Flush any partial message and protocol event left in
	 * the RX window before resetting the protocol layer.  Without this, a
	 * retained-dock CC reset can deliver Source_Capabilities but then expose
	 * a stale hard reset before TCPM has transmitted its Request.
	 *
	 * This is the same RX-buffer flush used by Samsung's
	 * sm5714_protocol_layer_reset().
	 */
	ret = regmap_write(sm->regmap, SM5714_REG_RX_BUF_ST, 0x10);
	if (ret)
		goto out;
	if (state3 & 0x06) {
		ret = regmap_write(sm->regmap, SM5714_REG_PD_CNTL4, 0x01);
		if (ret)
			goto out;
	}

	/* Reading the interrupt block clears stale edge latches. */
	ret = regmap_bulk_read(sm->regmap, SM5714_REG_INT1,
			       pending, sizeof(pending));
	if (ret)
		goto out;
	ret = regmap_bulk_write(sm->regmap, SM5714_REG_MASK1,
				masks, sizeof(masks));
out:
	mutex_unlock(&sm->lock);
	return ret;
}

static int sm5714_usbpd_init(struct tcpc_dev *tcpc)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);

	if (sm->quiet) {
		sm->pending_init = true;
		return 0;
	}

	return sm5714_usbpd_hw_init(sm);
}

static int sm5714_usbpd_get_vbus(struct tcpc_dev *tcpc)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	unsigned int status;
	int ret;

	if (sm->quiet)
		return sm->cached_vbus;

	ret = regmap_read(sm->regmap, SM5714_REG_STATUS1, &status);
	if (ret)
		return ret;

	/*
	 * STATUS1.VBUS_POK reports an external source but stays low while the
	 * companion charger supplies VBUS from its OTG boost.  Returning false
	 * in that state makes TCPM tear a valid source attachment down after
	 * tSrcTurnOn (480 ms), before a bus-powered hub can enumerate.
	 */
	sm->cached_vbus = !!(status & SM5714_INT1_VBUS_POK) ||
			  sm5714_battery_is_otg_active();
	return sm->cached_vbus;
}

static enum typec_cc_status sm5714_usbpd_rp_status(unsigned int cc)
{
	switch (cc & SM5714_CC_RP_MASK) {
	case 0x08:
		return TYPEC_CC_RP_1_5;
	case 0x10:
	case 0x18:
		return TYPEC_CC_RP_3_0;
	default:
		return TYPEC_CC_RP_DEF;
	}
}

static int sm5714_usbpd_get_current_limit(struct tcpc_dev *tcpc)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	unsigned int cc;
	int ret;

	if (sm->quiet)
		return sm->cached_current_limit;

	ret = regmap_read(sm->regmap, SM5714_REG_CC_STATUS, &cc);
	if (ret)
		return ret;

	switch (sm5714_usbpd_rp_status(cc)) {
	case TYPEC_CC_RP_3_0:
		sm->cached_current_limit = 3000;
		break;
	case TYPEC_CC_RP_1_5:
		sm->cached_current_limit = 1500;
		break;
	default:
		sm->cached_current_limit = 500;
		break;
	}
	return sm->cached_current_limit;
}

static int sm5714_usbpd_get_cc(struct tcpc_dev *tcpc,
			       enum typec_cc_status *cc1,
			       enum typec_cc_status *cc2)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	enum typec_cc_status active = TYPEC_CC_OPEN;
	enum typec_cc_status inactive = TYPEC_CC_OPEN;
	unsigned int cc;
	bool flipped;
	int ret;

	if (sm->quiet) {
		*cc1 = sm->cached_cc1;
		*cc2 = sm->cached_cc2;
		return 0;
	}

	ret = regmap_read(sm->regmap, SM5714_REG_CC_STATUS, &cc);
	if (ret)
		return ret;

	switch (cc & SM5714_CC_ATTACH_MASK) {
	case SM5714_CC_ATTACH_SOURCE:
		active = sm5714_usbpd_rp_status(cc);
		break;
	case SM5714_CC_ATTACH_SINK:
		active = TYPEC_CC_RD;
		/*
		 * Samsung calls bit 6 CABLE_TYPE.  In source/host mode it
		 * denotes Ra on the unused CC pin and the downstream driver
		 * immediately enables VCONN.  Report Ra to TCPM so its normal
		 * policy requests VCONN through sm5714_usbpd_set_vconn().
		 */
		if (cc & SM5714_CC_POWERED_CABLE)
			inactive = TYPEC_CC_RA;
		break;
	case SM5714_CC_ATTACH_AUDIO:
		*cc1 = TYPEC_CC_RA;
		*cc2 = TYPEC_CC_RA;
		sm->cached_cc1 = *cc1;
		sm->cached_cc2 = *cc2;
		return 0;
	default:
		break;
	}

	flipped = cc & SM5714_CC_FLIPPED;
	*cc1 = flipped ? inactive : active;
	*cc2 = flipped ? active : inactive;
	sm->cached_cc1 = *cc1;
	sm->cached_cc2 = *cc2;
	return 0;
}

static int sm5714_usbpd_set_cc(struct tcpc_dev *tcpc,
			       enum typec_cc_status cc)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	unsigned int role;
	unsigned int status;
	int ret;

	if (sm->quiet)
		return 0;

	mutex_lock(&sm->lock);
	switch (cc) {
	case TYPEC_CC_OPEN:
		sm->pr_swap_src_to_snk = false;
		sm->pr_swap_snk_to_src = false;
		sm5714_usbpd_set_cc_hold(sm, 0);
		ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x88);
		break;
	case TYPEC_CC_RD:
		ret = regmap_read(sm->regmap, SM5714_REG_CC_STATUS,
				  &status);
		if (ret)
			break;
		if ((status & SM5714_CC_ATTACH_MASK) ==
		    SM5714_CC_ATTACH_SOURCE)
			break;
		if (sm->pr_swap_src_to_snk) {
			/*
			 * Apply an in-place Source -> Sink PR_SWAP.  Forcing
			 * CC_CNTL1/3 here briefly opens both CC pins and the
			 * powered dock disappears before TCPM can complete the
			 * swap.  Samsung's driver toggles bit 0 of CC_CNTL7 for
			 * both PR_SWAP directions; the SM5714 then changes the
			 * pull while preserving the existing attachment.
			 */
			ret = sm5714_usbpd_set_cc_hold(sm, 0x10);
			if (!ret)
				ret = regmap_read(sm->regmap,
						  SM5714_REG_CC_CNTL7, &role);
			if (!ret)
				ret = regmap_write(sm->regmap,
						   SM5714_REG_CC_CNTL7,
						   role ^ BIT(0));
			if (!ret)
				dev_info(sm->dev,
					 "Source-to-Sink PR_SWAP: CC hold applied\n");
			break;
		}

		/* No natural DRP attachment exists: force sink/UFP. */
		ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, 0x45);
		if (!ret)
			ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL3,
					   0x82);
		break;
	case TYPEC_CC_RP_DEF:
	case TYPEC_CC_RP_1_5:
	case TYPEC_CC_RP_3_0:
		/*
		 * Force source/DFP mode with the board's stock Rp advertisement.
		 *
		 * TCPM derives its initial Rp from the source PDO and asks for
		 * RP_1_5 for the 900 mA OTG supply.  On this SM5714, however,
		 * CC_CNTL1=0x59 repeatedly drops an attached passive OTG dongle.
		 * Samsung's X710 driver explicitly changes PLUG_CTRL_RP180 back
		 * to PLUG_CTRL_RP80 (CC_CNTL1=0x49) on source attachment, before
		 * enabling VBUS.  Keep that hardware-specific behaviour here.
		 * PD-capable partners still learn the real 900 mA limit from the
		 * source PDO; non-PD accessories see the safe default USB current.
		 */
		ret = regmap_read(sm->regmap, SM5714_REG_CC_STATUS,
				  &status);
		if (ret)
			break;
		if ((status & SM5714_CC_ATTACH_MASK) ==
		    SM5714_CC_ATTACH_SINK) {
			/*
			 * The autonomous DRP engine already owns this natural
			 * attachment.  Samsung leaves mode 0x40/0x80 intact
			 * and only changes the Rp selection in bits 5:4.
			 * Forcing 0x49/0x81 here generates an immediate DETACH.
			 */
			ret = regmap_update_bits(sm->regmap,
						 SM5714_REG_CC_CNTL1,
						 GENMASK(5, 4), 0);
			break;
		}
		if (sm->pr_swap_snk_to_src) {
			/* Apply the inverse Sink -> Source PR_SWAP in place. */
			ret = regmap_read(sm->regmap, SM5714_REG_CC_CNTL7,
					  &role);
			if (!ret)
				ret = regmap_write(sm->regmap,
						   SM5714_REG_CC_CNTL7,
						   role ^ BIT(0));
			if (!ret)
				dev_info(sm->dev,
					 "Sink-to-Source PR_SWAP: Rp applied\n");
			break;
		}

		/* No natural DRP attachment exists: force source/DFP. */
		ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, 0x49);
		if (!ret)
			ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL3,
					   0x81);
		break;
	default:
		ret = -EOPNOTSUPP;
		break;
	}
	mutex_unlock(&sm->lock);

	return ret;
}

static int sm5714_usbpd_start_toggling(struct tcpc_dev *tcpc,
				       enum typec_port_type port_type,
				       enum typec_cc_status cc)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	unsigned int val = 0x40;
	int ret;

	if (sm->quiet)
		return 0;

	/*
	 * The SM5714 has an autonomous DRP state machine.  Samsung's NORMAL_DRP
	 * configuration selects it with CC_CNTL1=0x40; bits 5:4 retain the Rp
	 * advertisement requested by TCPM.  Using the hardware state machine is
	 * not merely an optimisation: software toggling would keep issuing I2C
	 * transfers after the QUP controller has suspended.
	 */
	if (port_type == TYPEC_PORT_SRC)
		return sm5714_usbpd_set_cc(tcpc, cc);
	if (port_type == TYPEC_PORT_SNK)
		return sm5714_usbpd_set_cc(tcpc, TYPEC_CC_RD);

	/*
	 * Use the same default Rp while the autonomous DRP engine toggles.
	 * See sm5714_usbpd_set_cc(): the stock X710 policy does not retain
	 * Rp 1.5 A after detecting a source/host attachment.
	 */

	mutex_lock(&sm->lock);
	sm->pr_swap_src_to_snk = false;
	sm->pr_swap_snk_to_src = false;
	sm5714_usbpd_set_cc_hold(sm, 0);
	ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, val);
	/*
	 * set_cc(OPEN) disables both CC comparators with CC_CNTL3=0x88.
	 * Merely selecting NORMAL_DRP in CC_CNTL1 does not clear that latch,
	 * leaving TCPM permanently unattached.  Samsung's downstream
	 * sm5714_check_cc_state() restores CC operation with 0x80.
	 */
	if (!ret)
		ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x80);
	mutex_unlock(&sm->lock);

	return ret;
}

static int sm5714_usbpd_set_polarity(struct tcpc_dev *tcpc,
				     enum typec_cc_polarity polarity)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);

	sm->polarity = polarity;
	return 0;
}

static int sm5714_usbpd_set_vconn(struct tcpc_dev *tcpc, bool on)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	u8 val;

	if (sm->quiet)
		return 0;

	if (!on)
		val = 0x18;
	else
		val = sm->polarity == TYPEC_POLARITY_CC1 ? 0x19 : 0x1a;

	return regmap_write(sm->regmap, SM5714_REG_CC_CNTL5, val);
}

static int sm5714_usbpd_set_vbus(struct tcpc_dev *tcpc, bool on, bool charge)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	int ret;

	if (sm->quiet)
		return 0;

	/*
	 * Samsung freezes the detected CC state before removing VBUS in a
	 * Source-to-Sink PR_SWAP.  TCPM already supplies the stock 25 ms and
	 * 350 ms timing windows; without this SM5714-specific latch the powered
	 * dock electrically detaches while it is taking over as the new source.
	 */
	if (!on && sm->pr_swap_src_to_snk) {
		mutex_lock(&sm->lock);
		ret = sm5714_usbpd_set_cc_hold(sm, 0x20);
		mutex_unlock(&sm->lock);
		if (ret)
			return ret;
		dev_info(sm->dev,
			 "Source-to-Sink PR_SWAP: CC state frozen\n");
	}

	/*
	 * The X710 stock driver pulses usbpd,otg_det high for 130 ms on every
	 * source attachment.  This board signal is distinct from the SM5714
	 * boost controls: without it the PTN3222 reaches host Connect Detect,
	 * but never observes the downstream USB2 pull-up.
	 */
	if (on && sm->otg_det_gpio) {
		gpiod_set_value_cansleep(sm->otg_det_gpio, 1);
		mod_delayed_work(system_dfl_wq, &sm->otg_det_work,
				 msecs_to_jiffies(130));
	}

	ret = sm5714_battery_set_otg(on);
	if (!ret && on && sm->pr_swap_snk_to_src) {
		sm->pr_swap_snk_to_src = false;
		dev_info(sm->dev,
			 "Sink-to-Source PR_SWAP: VBUS source enabled\n");
	}
	if (ret || !on) {
		cancel_delayed_work(&sm->otg_det_work);
		if (sm->otg_det_gpio)
			gpiod_set_value_cansleep(sm->otg_det_gpio, 0);
	}

	return ret;
}

static int sm5714_usbpd_set_current_limit(struct tcpc_dev *tcpc,
					  u32 max_ma, u32 mv)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	int ret;

	if (sm->quiet)
		return 0;

	ret = sm5714_battery_set_pd_contract(mv, max_ma);
	if (ret)
		return ret;

	sm->negotiated_mv = mv;
	sm->negotiated_ma = max_ma;
	dev_info(sm->dev, "USB-PD contract: %u mV, %u mA\n", mv, max_ma);
	return 0;
}

static int sm5714_usbpd_set_pd_rx(struct tcpc_dev *tcpc, bool on)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	unsigned int state3;
	int ret;

	if (sm->quiet)
		return 0;

	mutex_lock(&sm->lock);
	if (on && !regmap_read(sm->regmap, SM5714_REG_PD_STATE3, &state3) &&
	    (state3 & 0x06)) {
		ret = sm5714_usbpd_protocol_layer_reset(sm);
		if (ret)
			dev_warn(sm->dev, "protocol layer reset failed: %d\n",
				 ret);
	}
	ret = regmap_write(sm->regmap, SM5714_REG_PD_CNTL1,
			   on ? 0x08 : 0x00);
	mutex_unlock(&sm->lock);

	return ret;
}

static bool sm5714_usbpd_consume_retained_sink_dfp(struct tcpc_dev *tcpc)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	bool retained = sm->retained_sink_dfp;

	sm->retained_sink_dfp = false;
	return retained;
}

static int sm5714_usbpd_set_roles(struct tcpc_dev *tcpc, bool attached,
				  enum typec_role role,
				  enum typec_data_role data)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	unsigned int val = 0;

	if (READ_ONCE(sm->quiet))
		return 0;

	if (role == TYPEC_SOURCE)
		val |= BIT(1);
	if (data == TYPEC_HOST)
		val |= BIT(0);

	return regmap_update_bits(sm->regmap, SM5714_REG_PD_CNTL2,
				  GENMASK(1, 0), val);
}

static int sm5714_usbpd_transmit(struct tcpc_dev *tcpc,
				 enum tcpm_transmit_type type,
				 const struct pd_message *msg,
				 unsigned int negotiated_rev)
{
	struct sm5714_usbpd *sm = tcpc_to_sm5714(tcpc);
	unsigned int count;
	u8 request;
	int ret;

	if (sm->quiet)
		return -EAGAIN;

	mutex_lock(&sm->lock);

	if (type == TCPC_TX_HARD_RESET) {
		ret = regmap_update_bits(sm->regmap, SM5714_REG_PD_CNTL4,
					 SM5714_PD_HARD_RESET,
					 SM5714_PD_HARD_RESET);
		goto out;
	}

	switch (type) {
	case TCPC_TX_SOP:
		request = 0x07;
		break;
	case TCPC_TX_SOP_PRIME:
		request = 0x17;
		break;
	case TCPC_TX_SOP_PRIME_PRIME:
		request = 0x27;
		break;
	default:
		ret = -EOPNOTSUPP;
		goto out;
	}

	count = pd_header_cnt_le(msg->header);
	ret = regmap_bulk_write(sm->regmap, SM5714_REG_TX_HEADER,
				&msg->header, sizeof(msg->header));
	if (ret)
		goto out;
	if (count) {
		ret = regmap_bulk_write(sm->regmap, SM5714_REG_TX_PAYLOAD,
					msg->payload,
					count * sizeof(msg->payload[0]));
		if (ret)
			goto out;
	}
	ret = regmap_write(sm->regmap, SM5714_REG_TX_REQ, request);
out:
	mutex_unlock(&sm->lock);
	return ret;
}

static bool sm5714_usbpd_receive(struct sm5714_usbpd *sm,
				 struct pd_message *out_msg,
				 enum tcpm_transmit_type *out_sop)
{
	struct pd_message msg = {};
	enum tcpm_transmit_type sop;
	unsigned int origin;
	unsigned int status;
	unsigned int count;
	bool valid = false;
	u8 type;
	int ret;

	ret = regmap_bulk_read(sm->regmap, SM5714_REG_RX_HEADER,
			       &msg.header, sizeof(msg.header));
	if (ret)
		return false;
	count = pd_header_cnt_le(msg.header);
	if (count > PD_MAX_PAYLOAD)
		goto acknowledge;
	if (count) {
		ret = regmap_bulk_read(sm->regmap, SM5714_REG_RX_PAYLOAD,
				       msg.payload,
				       count * sizeof(msg.payload[0]));
		if (ret)
			goto acknowledge;
	}
	ret = regmap_read(sm->regmap, SM5714_REG_RX_SRC, &origin);
	if (ret)
		goto acknowledge;

	switch (origin & 0x0f) {
	case 0:
		sop = TCPC_TX_SOP;
		break;
	case 1:
		sop = TCPC_TX_SOP_PRIME;
		break;
	case 2:
		sop = TCPC_TX_SOP_PRIME_PRIME;
		break;
	default:
		goto acknowledge;
	}

	type = pd_header_type_le(msg.header);
	if (sop == TCPC_TX_SOP && !count && type == PD_CTRL_PR_SWAP) {
		ret = regmap_read(sm->regmap, SM5714_REG_CC_STATUS, &status);
		if (!ret) {
			if ((status & SM5714_CC_ATTACH_MASK) ==
			    SM5714_CC_ATTACH_SINK)
				sm->pr_swap_src_to_snk = true;
			else if ((status & SM5714_CC_ATTACH_MASK) ==
				 SM5714_CC_ATTACH_SOURCE)
				sm->pr_swap_snk_to_src = true;
		}
	}
	if (sop == TCPC_TX_SOP && !count && type == PD_CTRL_PS_RDY &&
	    sm->pr_swap_src_to_snk) {
		ret = sm5714_usbpd_set_cc_hold(sm, 0);
		if (!ret) {
			sm->pr_swap_src_to_snk = false;
			dev_info(sm->dev,
				 "Source-to-Sink PR_SWAP: CC hold released\n");
		}
	}
	*out_msg = msg;
	*out_sop = sop;
	valid = true;

acknowledge:
	regmap_write(sm->regmap, SM5714_REG_RX_BUF, 0x80);
	return valid;
}

static int sm5714_usbpd_handle_interrupts(struct sm5714_usbpd *sm)
{
	struct pd_message rx_msg = {};
	enum tcpm_transmit_type rx_sop = TCPC_TX_SOP;
	enum tcpm_transmit_status tx_status = TCPC_TX_SUCCESS;
	bool has_rx = false;
	bool has_tx = false;
	bool has_hrst = false;
	u8 intr[5];
	int ret;

	mutex_lock(&sm->lock);
	ret = regmap_bulk_read(sm->regmap, SM5714_REG_INT1,
			       intr, sizeof(intr));
	if (ret)
		goto out;

	if (intr[3] & SM5714_INT4_RX_DONE)
		has_rx = sm5714_usbpd_receive(sm, &rx_msg, &rx_sop);
	if (intr[3] & SM5714_INT4_TX_DONE) {
		has_tx = true;
		tx_status = TCPC_TX_SUCCESS;
	} else if (intr[3] & SM5714_INT4_HCRST_DONE) {
		sm5714_usbpd_protocol_layer_reset(sm);
		has_tx = true;
		tx_status = TCPC_TX_SUCCESS;
	} else if (intr[3] & SM5714_INT4_TX_DISCARD) {
		has_tx = true;
		tx_status = TCPC_TX_DISCARDED;
	} else if (intr[3] & SM5714_INT4_TX_SOP_ERR) {
		has_tx = true;
		tx_status = TCPC_TX_FAILED;
	}
	if (intr[3] & SM5714_INT4_HRST_RX) {
		sm->pr_swap_src_to_snk = false;
		sm->pr_swap_snk_to_src = false;
		sm5714_usbpd_set_cc_hold(sm, 0);
		sm5714_usbpd_protocol_layer_reset(sm);
		has_hrst = true;
	}
	if (intr[0] & (SM5714_INT1_ATTACH | SM5714_INT1_VBUS_POK))
		sm->cc_reset_recovery_pending = false;
out:
	mutex_unlock(&sm->lock);

	if (ret)
		return ret;

	if (has_rx)
		tcpm_pd_receive(sm->port, &rx_msg, rx_sop);
	if (has_tx)
		tcpm_pd_transmit_complete(sm->port, tx_status);
	if (has_hrst)
		tcpm_pd_hard_reset(sm->port);

	if (intr[0] & (SM5714_INT1_ATTACH | SM5714_INT1_DETACH) ||
	    intr[1] & SM5714_INT2_SRC_ADV)
		tcpm_cc_change(sm->port);
	if (intr[0] & SM5714_INT1_VBUS_POK ||
	    intr[1] & SM5714_INT2_VBUS_0V) {
		bool skip_dup_vbus_off = false;

		/*
		 * During a Source-to-Sink PR_SWAP, VBUS_POK drops first and
		 * VBUS_0V fires ~200 ms later once the rail finishes bleeding.
		 * Because this driver does not implement is_vbus_vsafe0v(),
		 * TCPM already treats the first VBUS off as VSAFE0V; reporting
		 * a second VBUS off in PR_SWAP_SRC_SNK_SOURCE_OFF_CC_DEBOUNCED
		 * hits _tcpm_pd_vbus_off()'s default branch and aborts PR_SWAP
		 * to SNK_UNATTACHED.
		 */
		if (!(intr[0] & SM5714_INT1_VBUS_POK) && !sm->cached_vbus) {
			unsigned int status1;

			if (!regmap_read(sm->regmap, SM5714_REG_STATUS1,
					 &status1) &&
			    !(status1 & SM5714_INT1_VBUS_POK) &&
			    !sm5714_battery_is_otg_active())
				skip_dup_vbus_off = true;
		}
		if (!skip_dup_vbus_off)
			tcpm_vbus_change(sm->port);
	}

	/*
	 * A VBUS transient while the OTG boost settles can make TCPM drop an
	 * attached partner even though the CC comparator still reports the
	 * partner.  TCPM then waits for a new CC edge that never comes, so
	 * the port stays dead until something re-reads the comparator.  Let
	 * the event settle, then resync once; if the partner really is gone,
	 * the resync only re-reports the open CC state.
	 */
	if (!sm->quiet && !sm->suspended && !sm->pr_swap_src_to_snk &&
	    (intr[0] & SM5714_INT1_DETACH ||
	     intr[1] & SM5714_INT2_VBUS_0V))
		mod_delayed_work(system_dfl_wq, &sm->cc_resync_work,
				 msecs_to_jiffies(1500));

	return 0;
}

static void sm5714_usbpd_irq_retry_work(struct work_struct *work)
{
	struct sm5714_usbpd *sm =
		container_of(to_delayed_work(work), struct sm5714_usbpd,
			     irq_retry_work);
	unsigned long flags;
	bool do_enable = false;

	if (READ_ONCE(sm->removing) || READ_ONCE(sm->suspended))
		return;

	if (sm5714_usbpd_handle_interrupts(sm)) {
		schedule_delayed_work(&sm->irq_retry_work,
				      msecs_to_jiffies(100));
		return;
	}

	if (sm->pending_init) {
		if (sm5714_usbpd_hw_init(sm)) {
			schedule_delayed_work(&sm->irq_retry_work,
					      msecs_to_jiffies(100));
			return;
		}
		sm->pending_init = false;
	}

	spin_lock_irqsave(&sm->irq_lock, flags);
	WRITE_ONCE(sm->quiet, false);
	if (sm->irq_masked) {
		sm->irq_masked = false;
		do_enable = true;
	}
	spin_unlock_irqrestore(&sm->irq_lock, flags);
	if (do_enable)
		enable_irq(sm->irq);

	/*
	 * Force one TCPM re-read even if the latched interrupt block was
	 * already cleared: the port state may have changed while the system
	 * was suspended, and the resume path deliberately did not look at it.
	 */
	tcpm_cc_change(sm->port);
	tcpm_vbus_change(sm->port);
}

static irqreturn_t sm5714_usbpd_irq(int irq, void *data)
{
	struct sm5714_usbpd *sm = data;
	unsigned long flags;

	if (READ_ONCE(sm->removing))
		return IRQ_HANDLED;

	spin_lock_irqsave(&sm->irq_lock, flags);
	if (sm->quiet || sm->suspended) {
		/*
		 * The tablet is suspended or resuming, with or without a
		 * charger attached.  Do not touch the bus from the IRQ path:
		 * mask the level IRQ and let the resume callback schedule the
		 * work once the I2C parent is usable again.
		 */
		if (!sm->irq_masked) {
			sm->irq_masked = true;
			disable_irq_nosync(sm->irq);
		}
		spin_unlock_irqrestore(&sm->irq_lock, flags);
		return IRQ_HANDLED;
	}
	spin_unlock_irqrestore(&sm->irq_lock, flags);

	if (sm5714_usbpd_handle_interrupts(sm)) {
		/*
		 * The controller IRQ is level-triggered and may fire while the
		 * I2C adapter is still resuming.  If the status read fails the
		 * line cannot be acknowledged, so mask it here and retry from
		 * process context once the bus is usable again.
		 */
		spin_lock_irqsave(&sm->irq_lock, flags);
		if (!sm->irq_masked) {
			sm->irq_masked = true;
			disable_irq_nosync(sm->irq);
		}
		spin_unlock_irqrestore(&sm->irq_lock, flags);
		schedule_delayed_work(&sm->irq_retry_work,
				      msecs_to_jiffies(50));
	}

	return IRQ_HANDLED;
}

static int sm5714_usbpd_suspend(struct device *dev)
{
	struct sm5714_usbpd *sm = dev_get_drvdata(dev);
	enum typec_cc_status cc1 = TYPEC_CC_RD, cc2 = TYPEC_CC_RD;
	unsigned int status;
	bool attached;
	unsigned long flags;
	bool need_drain;
	bool do_enable = false;
	bool allow_wake;
	int limit;
	int ret;

	/*
	 * From here until the resume callback, the IRQ handler must not touch
	 * the bus.  A GPIO/PMIC wake IRQ can fire before the I2C parent has
	 * resumed, and that early transfer is what wedges the resume.
	 */
	spin_lock_irqsave(&sm->irq_lock, flags);
	WRITE_ONCE(sm->suspended, true);
	need_drain = sm->quiet || sm->irq_masked;
	spin_unlock_irqrestore(&sm->irq_lock, flags);

	/*
	 * Do not let deferred bus work survive into the sleep window.  A
	 * deferred resume can still be pending if the system is suspended
	 * again straight after waking.
	 */
	cancel_delayed_work_sync(&sm->irq_retry_work);
	cancel_delayed_work_sync(&sm->cc_resync_work);
	if (need_drain && !sm5714_usbpd_handle_interrupts(sm)) {
		if (sm->pending_init && !sm5714_usbpd_hw_init(sm))
			sm->pending_init = false;
		spin_lock_irqsave(&sm->irq_lock, flags);
		WRITE_ONCE(sm->quiet, false);
		if (sm->irq_masked) {
			sm->irq_masked = false;
			do_enable = true;
		}
		spin_unlock_irqrestore(&sm->irq_lock, flags);
		if (do_enable)
			enable_irq(sm->irq);
	}

	ret = regmap_read(sm->regmap, SM5714_REG_STATUS1, &status);
	if (ret) {
		/*
		 * If the charger state cannot be read, stay conservative:
		 * neither arm the detach wakeup nor let an unknown event hit
		 * the bus during the resume window.
		 */
		attached = true;
		sm->cached_vbus = 1;
	} else {
		/*
		 * STATUS1.VBUS_POK stays low while a charger powers the board
		 * through the companion charger, so it is not a usable "no
		 * charger" indicator on its own.  ATTACH tells us whether a
		 * Type-C partner is present.
		 */
		attached = !!(status & (SM5714_INT1_VBUS_POK |
					SM5714_INT1_ATTACH)) ||
			   sm5714_battery_is_otg_active();
		sm->cached_vbus = !!(status & SM5714_INT1_VBUS_POK) ||
				  sm5714_battery_is_otg_active();
	}

	spin_lock_irqsave(&sm->irq_lock, flags);
	allow_wake = device_may_wakeup(dev) && !attached &&
		     !sm->quiet && !sm->irq_masked && !sm->pending_init;
	spin_unlock_irqrestore(&sm->irq_lock, flags);

	if (allow_wake) {
		if (!sm->wake_armed) {
			sm->wake_armed = true;
			enable_irq_wake(sm->irq);
		}
		return 0;
	}

	if (sm->wake_armed) {
		sm->wake_armed = false;
		disable_irq_wake(sm->irq);
	}

	/*
	 * A charger detach must not wake the system: the detach IRQ runs while
	 * the I2C controller is still resuming, and that resume path can hang
	 * until the PMIC hard-resets the SoC.  Keep the PD contract and the
	 * TCPM port alive, but go quiet for the whole sleep: the IRQ handler
	 * masks the line without touching the bus, all tcpc callbacks return
	 * cached values, and a delayed work processes the latched event only
	 * after the system has settled.
	 */

	/* Seed the values reported while the bus is off limits. */
	limit = sm5714_usbpd_get_current_limit(&sm->tcpc);
	sm->cached_current_limit = limit > 0 ? limit : 500;
	if (sm5714_usbpd_get_cc(&sm->tcpc, &cc1, &cc2)) {
		sm->cached_cc1 = TYPEC_CC_RD;
		sm->cached_cc2 = TYPEC_CC_RD;
	} else {
		sm->cached_cc1 = cc1;
		sm->cached_cc2 = cc2;
	}

	spin_lock_irqsave(&sm->irq_lock, flags);
	WRITE_ONCE(sm->quiet, true);
	spin_unlock_irqrestore(&sm->irq_lock, flags);
	return 0;
}

static int sm5714_usbpd_resume(struct device *dev)
{
	struct sm5714_usbpd *sm = dev_get_drvdata(dev);
	unsigned long flags;
	bool was_quiet, was_masked;

	/*
	 * The I2C parent has resumed before this callback, so the bus is
	 * usable again.  Any IRQ that arrived before this point only masked
	 * the line; schedule its latched event now.
	 */
	spin_lock_irqsave(&sm->irq_lock, flags);
	WRITE_ONCE(sm->suspended, false);
	was_quiet = sm->quiet;
	was_masked = sm->irq_masked;
	spin_unlock_irqrestore(&sm->irq_lock, flags);

	if (sm->wake_armed) {
		sm->wake_armed = false;
		disable_irq_wake(sm->irq);
	}

	if (was_quiet) {
		/*
		 * The controller was quiet for the sleep window.  Let the
		 * system finish resuming before touching the bus; the retry
		 * work clears the latched event, drops ->quiet and enables the
		 * IRQ.
		 */
		mod_delayed_work(system_dfl_wq, &sm->irq_retry_work,
				 msecs_to_jiffies(1500));
	} else if (was_masked) {
		mod_delayed_work(system_dfl_wq, &sm->irq_retry_work,
				 msecs_to_jiffies(10));
	}

	return 0;
}

static DEFINE_SIMPLE_DEV_PM_OPS(sm5714_usbpd_pm_ops,
				sm5714_usbpd_suspend, sm5714_usbpd_resume);

/*
 * Force a brief software CC detach (Rp 200 ms -> OPEN 100 ms) on a plain
 * charger/source attachment so the source resets its PD 3.0 state and resends
 * Source_Capabilities with PPS APDOs, without requiring a physical re-plug.
 *
 * Refuse if the bus is suspended/quiet, OTG is active, or the partner is in
 * Sink/DFP (Host) mode (e.g. a USB-C dock/hub) so we never drop active USB/DP
 * peripherals.
 */
int sm5714_usbpd_reset_cc_source(void)
{
	struct sm5714_usbpd *sm;
	unsigned int cc, roles;
	int ret;

	mutex_lock(&sm5714_usbpd_inst_lock);
	sm = sm5714_usbpd_inst;
	if (!sm || sm->removing || sm->suspended || sm->quiet ||
	    sm->irq_masked || sm5714_battery_is_otg_active()) {
		mutex_unlock(&sm5714_usbpd_inst_lock);
		return -EBUSY;
	}

	mutex_lock(&sm->lock);
	ret = regmap_read(sm->regmap, SM5714_REG_CC_STATUS, &cc);
	if (ret)
		goto out_unlock;
	if ((cc & SM5714_CC_ATTACH_MASK) != SM5714_CC_ATTACH_SOURCE) {
		ret = -ENOTCONN;
		goto out_unlock;
	}
	ret = regmap_read(sm->regmap, SM5714_REG_PD_CNTL2, &roles);
	if (ret)
		goto out_unlock;
	if (roles & BIT(0)) {
		/* Sink/DFP (host) means a dock/hub is active; do not disturb. */
		ret = -EBUSY;
		goto out_unlock;
	}

	dev_info(sm->dev, "resetting CC source attachment to re-negotiate PD\n");
	sm->pr_swap_src_to_snk = false;
	sm->pr_swap_snk_to_src = false;
	sm5714_usbpd_set_cc_hold(sm, 0);
	regmap_write(sm->regmap, SM5714_REG_PD_CNTL1, 0x00);
	regmap_write(sm->regmap, SM5714_REG_RX_BUF_ST, 0x10);
	ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, 0x49);
	if (ret)
		goto err_restore_drp;
	ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x81);
	if (ret)
		goto err_restore_drp;
	msleep(200);
	ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x88);
	if (ret)
		goto err_restore_drp;
	msleep(100);
	goto out_unlock;
err_restore_drp:
	regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, 0x40);
	regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x80);
out_unlock:
	mutex_unlock(&sm->lock);

	if (!ret) {
		unsigned int cc_cntl3;

		/*
		 * Let TCPM observe CC=OPEN so it transitions through
		 * SNK_UNATTACHED -> DRP_TOGGLING -> start_toggling() and runs a
		 * clean PD 3.0 handshake from scratch.
		 */
		tcpm_cc_change(sm->port);
		tcpm_vbus_change(sm->port);

		/*
		 * Ensure the SM5714 CC comparators are never left disabled at
		 * CC_CNTL3=0x88 if TCPM did not immediately call
		 * start_toggling() (e.g. slow VBUS bleed or adapter restart).
		 */
		msleep(50);
		mutex_lock(&sm->lock);
		if (!READ_ONCE(sm->removing) && !READ_ONCE(sm->suspended) &&
		    !READ_ONCE(sm->quiet) &&
		    !regmap_read(sm->regmap, SM5714_REG_CC_CNTL3, &cc_cntl3) &&
		    (cc_cntl3 & BIT(3))) {
			if (regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, 0x45) ||
			    regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x82))
				dev_warn(sm->dev,
					 "failed to pulse DRP comparators after CC reset\n");
			msleep(50);
			if (regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, 0x40) ||
			    regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x80))
				dev_warn(sm->dev,
					 "failed to restore DRP comparators after CC reset\n");
			else
				dev_info(sm->dev,
					 "restored SM5714 DRP comparators after CC reset\n");
		}
		sm->cc_reset_recovery_pending = true;
		mutex_unlock(&sm->lock);

		mod_delayed_work(system_dfl_wq, &sm->cc_resync_work,
				 msecs_to_jiffies(2500));
	}

	mutex_unlock(&sm5714_usbpd_inst_lock);
	return ret;
}
EXPORT_SYMBOL_GPL(sm5714_usbpd_reset_cc_source);

static int sm5714_usbpd_probe(struct i2c_client *client)
{
	struct device *dev = &client->dev;
	struct sm5714_usbpd *sm;
	unsigned int cc;
	unsigned int retained_roles;
	int ret;

	sm = devm_kzalloc(dev, sizeof(*sm), GFP_KERNEL);
	if (!sm)
		return -ENOMEM;

	sm->dev = dev;
	sm->irq = client->irq;
	sm->cached_current_limit = 500;
	sm->cached_cc1 = TYPEC_CC_OPEN;
	sm->cached_cc2 = TYPEC_CC_OPEN;
	sm->regmap = devm_regmap_init_i2c(client,
					  &sm5714_usbpd_regmap_config);
	if (IS_ERR(sm->regmap))
		return PTR_ERR(sm->regmap);
	mutex_init(&sm->lock);
	spin_lock_init(&sm->irq_lock);
	INIT_DELAYED_WORK(&sm->cc_resync_work, sm5714_usbpd_cc_resync_work);
	INIT_DELAYED_WORK(&sm->otg_det_work, sm5714_usbpd_otg_det_work);
	INIT_DELAYED_WORK(&sm->irq_retry_work, sm5714_usbpd_irq_retry_work);
	i2c_set_clientdata(client, sm);

	sm->otg_det_gpio = devm_gpiod_get_optional(dev, "otg-det",
						   GPIOD_OUT_LOW);
	if (IS_ERR(sm->otg_det_gpio))
		return dev_err_probe(dev, PTR_ERR(sm->otg_det_gpio),
				     "failed to acquire OTG-detect GPIO\n");

	sm->connector = device_get_named_child_node(dev, "connector");
	if (!sm->connector)
		return dev_err_probe(dev, -EINVAL,
				     "missing usb-c-connector child\n");

	/*
	 * A powered dock and the SM5714 both survive a warm tablet reboot.  Save
	 * the controller's old local data role before tcpm_register_port()
	 * clears it while constructing the new unattached state.  CC must still
	 * describe a source attachment, so a previous PC/device connection can
	 * never seed DFP here.
	 */
	ret = regmap_read(sm->regmap, SM5714_REG_PD_CNTL2, &retained_roles);
	if (ret)
		goto put_fwnode;
	ret = regmap_read(sm->regmap, SM5714_REG_CC_STATUS, &cc);
	if (ret)
		goto put_fwnode;
	sm->retained_sink_dfp =
		(retained_roles & BIT(0)) &&
		((cc & SM5714_CC_ATTACH_MASK) == SM5714_CC_ATTACH_SOURCE);
	/*
	 * Any powered source keeps its old PD state across a warm tablet
	 * reboot and will not send Source_Capabilities again until it sees a
	 * real CC detach.  That applies to a plain charger just as much as to
	 * a dock: the charger saw Rd long before Linux probes, so without this
	 * reset the port stays at Type-C 5 V/3 A (DCP) until the cable is
	 * physically re-plugged.  Present Rp briefly to create the detach,
	 * then leave both pins open; TCPM starts normal DRP toggling and the
	 * source negotiates power, USB and altmodes from scratch exactly as
	 * it does after a physical reconnect.
	 */
	if ((cc & SM5714_CC_ATTACH_MASK) == SM5714_CC_ATTACH_SOURCE) {
		if (sm->retained_sink_dfp)
			dev_info(dev, "retained Sink/DFP role detected\n");
		else
			dev_info(dev,
				 "powered source retained across reboot, resetting CC\n");
		ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL1, 0x49);
		if (ret)
			goto put_fwnode;
		ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x81);
		if (ret)
			goto put_fwnode;
		msleep(200);
		ret = regmap_write(sm->regmap, SM5714_REG_CC_CNTL3, 0x88);
		if (ret)
			goto put_fwnode;
		msleep(50);
		sm->retained_sink_dfp = false;
		sm->retained_dock_reset = true;
		dev_info(dev, "reset retained source with a CC detach before TCPM\n");
	}

	sm->tcpc.fwnode = sm->connector;
	/*
	 * A powered USB-C dock stays Source/UFP across an X710 reboot.  It is
	 * the power source but the USB data peripheral, so recover as
	 * Sink/DFP when its retained role appears in the first PD reply.
	 */
	sm->tcpc.adopt_retained_source_ufp = true;
	sm->tcpc.consume_retained_sink_dfp =
		sm5714_usbpd_consume_retained_sink_dfp;
	sm->tcpc.init = sm5714_usbpd_init;
	sm->tcpc.get_vbus = sm5714_usbpd_get_vbus;
	sm->tcpc.get_current_limit = sm5714_usbpd_get_current_limit;
	sm->tcpc.set_cc = sm5714_usbpd_set_cc;
	sm->tcpc.get_cc = sm5714_usbpd_get_cc;
	sm->tcpc.set_polarity = sm5714_usbpd_set_polarity;
	sm->tcpc.set_vconn = sm5714_usbpd_set_vconn;
	sm->tcpc.set_vbus = sm5714_usbpd_set_vbus;
	sm->tcpc.set_current_limit = sm5714_usbpd_set_current_limit;
	sm->tcpc.set_pd_rx = sm5714_usbpd_set_pd_rx;
	sm->tcpc.set_roles = sm5714_usbpd_set_roles;
	sm->tcpc.start_toggling = sm5714_usbpd_start_toggling;
	sm->tcpc.pd_transmit = sm5714_usbpd_transmit;

	sm->port = tcpm_register_port(dev, &sm->tcpc);
	if (IS_ERR(sm->port)) {
		ret = PTR_ERR(sm->port);
		goto put_fwnode;
	}

	ret = devm_request_threaded_irq(dev, client->irq, NULL,
					sm5714_usbpd_irq,
					IRQF_ONESHOT | IRQF_TRIGGER_LOW,
					dev_name(dev), sm);
	if (ret)
		goto unregister_port;

	device_init_wakeup(dev, true);
	/*
	 * CC comparators settle after the autonomous DRP machine is enabled.
	 * tcpm_register_port() can see Rp before the charger has raised VBUS:
	 * TCPM then spends about 1.02 seconds in PORT_RESET/PORT_RESET_WAIT_OFF.
	 * An earlier 250 ms resync was consumed inside that reset and left TCPM
	 * in TOGGLING forever when the physical attach edge predated the IRQ
	 * registration.  Wait until both that reset and VBUS ramp have finished.
	 *
	 * This remains deliberately scheduled only once: re-arming it from
	 * start_toggling() feeds back through tcpm_cc_change() and oscillates
	 * between host and unattached.
	 */
	/*
	 * A retained-dock reset creates a fresh physical CC/VBUS edge after the
	 * IRQ is registered.  Its first Source_Capabilities can still be in
	 * flight at 1.5 s, so do not let the fallback resync interrupt that
	 * negotiation.  Keep the fallback, but move it beyond the normal PD and
	 * altmode discovery window.
	 */
	mod_delayed_work(system_dfl_wq, &sm->cc_resync_work,
			 msecs_to_jiffies(sm->retained_dock_reset ? 3000 :
					  1500));
	mutex_lock(&sm5714_usbpd_inst_lock);
	sm5714_usbpd_inst = sm;
	mutex_unlock(&sm5714_usbpd_inst_lock);
	dev_info(dev, "SM5714 USB Type-C/PD controller registered\n");
	return 0;

unregister_port:
	tcpm_unregister_port(sm->port);
put_fwnode:
	fwnode_handle_put(sm->connector);
	return ret;
}

static void sm5714_usbpd_remove(struct i2c_client *client)
{
	struct sm5714_usbpd *sm = i2c_get_clientdata(client);

	mutex_lock(&sm5714_usbpd_inst_lock);
	if (sm5714_usbpd_inst == sm)
		sm5714_usbpd_inst = NULL;
	mutex_unlock(&sm5714_usbpd_inst_lock);

	WRITE_ONCE(sm->removing, true);
	disable_irq(sm->irq);
	cancel_delayed_work_sync(&sm->cc_resync_work);
	cancel_delayed_work_sync(&sm->otg_det_work);
	cancel_delayed_work_sync(&sm->irq_retry_work);
	if (sm->otg_det_gpio)
		gpiod_set_value_cansleep(sm->otg_det_gpio, 0);
	if (sm->wake_armed) {
		sm->wake_armed = false;
		disable_irq_wake(sm->irq);
	}
	tcpm_unregister_port(sm->port);
	fwnode_handle_put(sm->connector);
}

static const struct of_device_id sm5714_usbpd_of_match[] = {
	{ .compatible = "siliconmitus,sm5714-usbpd" },
	{ }
};
MODULE_DEVICE_TABLE(of, sm5714_usbpd_of_match);

static struct i2c_driver sm5714_usbpd_driver = {
	.driver = {
		.name = "sm5714-usbpd",
		.of_match_table = sm5714_usbpd_of_match,
		.pm = pm_sleep_ptr(&sm5714_usbpd_pm_ops),
	},
	.probe = sm5714_usbpd_probe,
	.remove = sm5714_usbpd_remove,
};
module_i2c_driver(sm5714_usbpd_driver);

MODULE_DESCRIPTION("Silicon Mitus SM5714 USB Type-C and PD controller");
MODULE_LICENSE("GPL");
