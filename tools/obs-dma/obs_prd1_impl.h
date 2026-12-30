/* SPDX-License-Identifier: GPL-2.0 */
/* Dedicated HP0 array writer. The module pins the DMA area until reboot. */
#include <linux/slab.h>
#include "obs_prd1.h"

enum { PRD_ID = 0x3cc, PRD_DATA = 0x3d0, PRD_PUT = 0x3d4,
       PRD_STATUS = 0x3d8, PRD_BASE = 0x3dc, PRD_SUBMIT = 0x3e0 };
enum { PRD_EXPAND = 1, PRD_MORE = 2, PRD_BUSY = 4, PRD_ERROR = 8, PRD_TOGGLE = 16 };
static DEFINE_MUTEX(prd_lock);
static atomic_t prd_opened = ATOMIC_INIT(0);
static struct region prd = { .len = OBS_PRD1_RECORDS * sizeof(u64) };
static bool prd_poisoned;
static u32 prd_token, prd_resume, prd_inputs_valid, prd_rules_valid;
static u64 prd_inputs[128], prd_rules[512];

static void prd_put(u32 kind, u32 index, u64 value)
{
	writel(lower_32_bits(value), csr + PRD_DATA);
	writel((kind << 29) | (index << 18) | (u32)(value >> 32), csr + PRD_PUT);
}

static int prd_load(void __user *user, struct obs_prd1_submit h, u32 *cmd)
{
	u32 status, i;
	u64 *v;

	if (h.count || h.more)
		return -EINVAL;
	if (h.previous) {
		if (h.previous != prd_resume)
			return -ESTALE;
		if (h.source_count || h.rule_count || h.flags || h.first || h.end || h.lo)
			return -EINVAL;
		*cmd = 1u << 17;
		return 0;
	}
	if (!h.source_count || h.source_count > 128 || !h.rule_count || h.rule_count > 512 ||
	    (h.flags & ~3u) || h.first >= h.end ||
	    h.end > OBS_PRD1_MAX_HZ + 1 || h.lo > OBS_PRD1_MAX_HZ ||
	    ((h.flags & OBS_PRD1_PAIRS) && h.source_count < 2))
		return -EINVAL;

	v = memdup_user((u8 __user *)user + sizeof(h),
			(h.source_count + h.rule_count) * sizeof(*v));
	if (IS_ERR(v))
		return PTR_ERR(v);
	for (i = 0; i < h.source_count; i++)
		if (v[i] > OBS_PRD1_MAX_HZ)
			goto invalid;
	for (i = 0; i < h.rule_count; i++) {
		u64 rule = v[h.source_count + i];
		u32 a = (rule >> 40) & 7, b = (rule >> 43) & 7;

		if (rule >> 50 || !a || a > 5 || b > 5 || (!!b != !!(h.flags & OBS_PRD1_PAIRS)))
			goto invalid;
	}
	prd_resume = 0;
	prd_put(3, 0, h.first);
	prd_put(4, 0, h.end);
	prd_put(5, 0, h.lo | ((u64)!!(h.flags & OBS_PRD1_INVERT) << 34));
	for (i = 0; i < h.source_count; i++) {
		if (i < prd_inputs_valid && prd_inputs[i] == v[i])
			continue;
		prd_put(1, i, v[i]);
		if (readl_poll_timeout(csr + PRD_STATUS, status, !(status & PRD_EXPAND), 0, 1000)) {
			prd_inputs_valid = 0;
			kfree(v);
			return -ETIMEDOUT;
		}
		prd_inputs[i] = v[i];
	}
	prd_inputs_valid = h.source_count;
	for (i = 0; i < h.rule_count; i++) {
		if (i < prd_rules_valid && prd_rules[i] == v[h.source_count + i])
			continue;
		prd_put(2, i, v[h.source_count + i]);
		prd_rules[i] = v[h.source_count + i];
	}
	prd_rules_valid = h.rule_count;
	kfree(v);
	*cmd = (h.source_count - 1) | ((h.rule_count - 1) << 7) |
		   ((h.flags & OBS_PRD1_PAIRS) << 16);
	return 0;
invalid:
	kfree(v);
	return -EINVAL;
}

static int prd_submit(void __user *user)
{
	struct obs_prd1_submit h;
	u32 status, submit, ack;
	int ret;

	if (prd_poisoned || readl(csr + PRD_ID) != OBS_PRD1_ID)
		return -EIO;
	if (copy_from_user(&h, user, sizeof(h)))
		return -EFAULT;
	status = readl(csr + PRD_STATUS);
	if (status & (PRD_BUSY | PRD_EXPAND))
		return -EBUSY;
	ack = status & PRD_TOGGLE;
	ret = prd_load(user, h, &submit);
	if (ret)
		return ret;
	prd_resume = 0;
	writel(lower_32_bits(prd.dma), csr + PRD_BASE);
	dma_wmb();
	writel((1u << 18) | submit, csr + PRD_SUBMIT);
	/* Maximum empty page scans 8128 pairs x 512 rules in 66.59 ms.
	 * Allow three such intervals including AXI delays. Timeout quarantines
	 * only PRD1. Never recycle storage with a possibly outstanding write. */
	if (readl_poll_timeout(csr + PRD_STATUS, status,
			       (status & PRD_TOGGLE) != ack && !(status & PRD_BUSY),
			       5, 200000)) {
		prd_poisoned = true;
		return -ETIMEDOUT;
	}
	if (status & PRD_ERROR)
		return -EIO;
	h.count = status >> 16;
	if (h.count > OBS_PRD1_RECORDS || ((status & PRD_MORE) && h.count != OBS_PRD1_RECORDS))
		return -EIO;
	if (!++prd_token)
		prd_token++;
	h.more = status & PRD_MORE ? prd_token : 0;
	dma_rmb();
	if (copy_to_user((u8 __user *)user + sizeof(h), prd.cpu, h.count * sizeof(u64)) ||
	    copy_to_user(user, &h, sizeof(h)))
		return -EFAULT;
	prd_resume = h.more;
	return 0;
}

static int prd_open(struct inode *inode, struct file *file)
{
	if (!capable(CAP_SYS_RAWIO))
		return -EPERM;
	return atomic_cmpxchg(&prd_opened, 0, 1) ? -EBUSY : 0;
}

static int prd_close(struct inode *inode, struct file *file)
{
	prd_inputs_valid = prd_rules_valid = prd_resume = 0;
	atomic_set(&prd_opened, 0);
	return 0;
}

static long prd_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	int ret;

	if (cmd != OBS_PRD1_SUBMIT)
		return -ENOTTY;
	mutex_lock(&prd_lock);
	ret = prd_submit((void __user *)arg);
	mutex_unlock(&prd_lock);
	return ret;
}

static const struct file_operations prd_fops = {
	.owner = THIS_MODULE, .open = prd_open, .release = prd_close,
	.unlocked_ioctl = prd_ioctl
};
static struct miscdevice prd_misc = {
	.minor = MISC_DYNAMIC_MINOR, .name = "obs_prd1", .fops = &prd_fops, .mode = 0600
};

static void prd_register(void)
{
	u64 start, end;
	unsigned int i;

	if (readl(csr + PRD_ID) != OBS_PRD1_ID)
		return;
	prd.cpu = dma_alloc_coherent(dev, prd.len, &prd.dma, GFP_KERNEL);
	if (!prd.cpu)
		goto disabled;
	start = prd.dma;
	end = start + prd.len;
	if (!start || (start & 127) || end > 0x20000000ULL ||
	    (start < 0x0e000000 && end > 0x06000000) ||
	    (start < 0x16040000 && end > 0x16000000) ||
	    (cap.cpu && cap_overlaps(start, end)))
		goto fail;
	for (i = 0; i < ARRAY_SIZE(regions); ++i)
		if (start < (u64)regions[i].dma + regions[i].len && end > regions[i].dma)
			goto fail;
	if (misc_register(&prd_misc))
		goto fail;
	pr_info("obs_prd1: HP0 DMA=%pad len=%zu pinned until reboot\n", &prd.dma, prd.len);
	return;
fail:
	dma_free_coherent(dev, prd.len, prd.cpu, prd.dma);
	prd.cpu = NULL;
disabled:
	pr_warn("obs_prd1: disabled, no usable DMA area or device registration\n");
}
