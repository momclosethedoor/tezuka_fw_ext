/* Included by obs_guard_impl.h. Caller holds obs_command_lock and has
 * checked CAP_SYS_RAWIO, SPI handoff state and the RF owner file. */
#define OBS_TASK_ID_REG 0x3b4
#define OBS_TASK_ID 0x314b5354U
#define OBS_TASK_DESCRIPTOR 0x3b8
#define OBS_TASK_STATUS 0x3bc
#define OBS_TASK_BANK_BYTES (65536U * 8U)

struct obs_task_header {
 u32 id, revision, count, previous;
};

struct obs_task_bank {
 void *cpu;
 dma_addr_t dma;
};
static struct obs_task_bank obs_tasks[2];

/* Banks stay pinned for the same lifetime as the guard. On platforms with
 * a smaller DMA alignment, keep the aligned interior of the allocation. */
static int obs_task_allocate(struct obs_task_bank *bank)
{
 size_t bytes = OBS_TASK_BANK_BYTES;
 dma_addr_t dma, start;
 void *cpu;

 if (bank->cpu)
  return 0;
 cpu = dma_alloc_coherent(obs_dma_dev, bytes, &dma, GFP_KERNEL);
 if (!cpu)
  return -ENOMEM;
 if (dma & (OBS_TASK_BANK_BYTES - 1)) {
  dma_free_coherent(obs_dma_dev, bytes, cpu, dma);
  bytes = 2 * OBS_TASK_BANK_BYTES - 1;
  cpu = dma_alloc_coherent(obs_dma_dev, bytes, &dma, GFP_KERNEL);
  if (!cpu)
   return -ENOMEM;
 }
 start = ALIGN(dma, OBS_TASK_BANK_BYTES);
 if (!start || start < dma || (u64)start + OBS_TASK_BANK_BYTES > 0x20000000ULL) {
  dma_free_coherent(obs_dma_dev, bytes, cpu, dma);
  return -ERANGE;
 }
 bank->cpu = (u8 *)cpu + (start - dma);
 bank->dma = start;
 return 0;
}

static int obs_task_publish(void __user *arg)
{
 struct obs_task_header h;
 struct obs_task_bank *bank;
 u32 old, descriptor, i;
 size_t bytes;
 int ret;

 if (obs_r(OBS_TASK_ID_REG) != OBS_TASK_ID)
  return -EOPNOTSUPP;
 if (copy_from_user(&h, arg, sizeof(h)))
  return -EFAULT;
 if (h.id != OBS_TASK_ID || !h.revision || h.revision > 2047 ||
     h.count > 65535 || h.previous >= h.revision)
  return -EINVAL;
 old = obs_r(OBS_TASK_DESCRIPTOR);
 if ((old >> 10) != h.previous)
  return -ESTALE;
 /* Even after a descriptor swap a read from the old bank can be in flight.
  * New reads after this test can only address the currently published bank. */
 if (obs_r(OBS_TASK_STATUS) & BIT(11))
  return -EAGAIN;
 bank = &obs_tasks[obs_tasks[0].cpu && (old & 1023) == (obs_tasks[0].dma >> 19)];
 ret = obs_task_allocate(bank);
 if (ret)
  return ret;
 bytes = h.count * 8;
 if (copy_from_user(bank->cpu, (u8 __user *)arg + sizeof(h), bytes))
  return -EFAULT;
 memset((u8 *)bank->cpu + bytes, 0, OBS_TASK_BANK_BYTES - bytes);
 for (i = 0; i < h.count; i++) {
  u32 field = get_unaligned_le32((u8 *)bank->cpu + i * 8 + 4);
  if (field && ((field & 0xf0000000U) != BIT(28)))
   return -EINVAL;
 }
 descriptor = (h.revision << 10) | (bank->dma >> 19);
 dma_wmb();
 obs_w(OBS_TASK_DESCRIPTOR, descriptor);
 return obs_r(OBS_TASK_DESCRIPTOR) == descriptor ? 0 : -EIO;
}
