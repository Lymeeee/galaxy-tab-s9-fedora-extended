/* SPDX-License-Identifier: GPL-2.0-only */
#ifndef _LINUX_PANEL_ANA38407_H
#define _LINUX_PANEL_ANA38407_H

#include <linux/types.h>

#if IS_ENABLED(CONFIG_DRM_PANEL_SAMSUNG_ANA38407)
int ana38407_atomic_set_hbm(unsigned int nits);
unsigned int ana38407_get_hbm_commit_phase(void);
#else
static inline int ana38407_atomic_set_hbm(unsigned int nits)
{
	return 0;
}

static inline unsigned int ana38407_get_hbm_commit_phase(void)
{
	return 0;
}
#endif

#endif /* _LINUX_PANEL_ANA38407_H */
