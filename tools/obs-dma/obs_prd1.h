/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
#ifndef OBS_PRD1_H
#define OBS_PRD1_H
#include <linux/types.h>

#define OBS_PRD1_SUBMIT 0x4f17
#define OBS_PRD1_ID 0x31445250U
#define OBS_PRD1_PAIRS 1u
#define OBS_PRD1_INVERT 2u
#define OBS_PRD1_MAX_HZ 13000000000ULL
#define OBS_PRD1_RECORDS 16384

/* /dev/obs_prd1. Allocate space for RECORDS words even on continuation.
 * In: source_count frequencies followed by rule_count instructions,
 * or just previous = last more token. Out: count links, more or zero. */
struct obs_prd1_submit {
	__u32 previous, source_count, rule_count, flags, count, more;
	__u64 first, end, lo;
	__u64 words[];
};
#endif
