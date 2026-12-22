/* SPDX-License-Identifier: GPL-2.0 */
#ifndef __ASM_SEEDBOX_H
#define __ASM_SEEDBOX_H
#include <linux/types.h>
#include <linux/init.h>
#include <linux/compiler.h>
u64 seedbox_read(void);
/* asm/vdso/processor.h: charge one turn of a relaxation loop. */
void seedbox_cpu_relax(void);
void __init seedbox_time_init(void);
void seedbox_idle(void);
void seedbox_syscall_progress(unsigned int scno);
/* mm/page_alloc.c: charge one direct reclaim attempt. */
void seedbox_reclaim_progress(void);
/* The current tick interrupted a progress charge: user time. */
bool seedbox_user_tick(void);
/* &page->exclusive_epoch, published at clock setup (seedbox.c). */
extern u64 *seedbox_exclusive_epoch;
/* EL0 clock fast path (seedbox_vector.S, seedbox_fast.c): zero when handled.
 * Its symbols carry the __efistub_ prefix, which scripts/mksysmap drops, so
 * kallsyms and every existing kernel address stay as they are. */
int __efistub_seedbox_fast_syscall(u64 a0, u64 a1, u64 nr);
/* seedbox.c: a masked yield at the run's bound, as seedbox_read makes one. */
void __efistub_seedbox_fast_yield(void);
struct timespec64;
/* kernel/time/timekeeping.c: a clock's syscall value for a claimed PV cycle. */
bool __efistub_seedbox_fast_timespec(int which, u64 cycles, struct timespec64 *ts);
/* seedbox.c: log a NIC transmit notify of this available index instead of
 * trapping, if nothing would interrupt or stop the guest at it. */
bool __efistub_seedbox_log_transmit(u16 avail);
struct virtqueue;
/* drivers/virtio/virtio_mmio.c: every virtqueue's notify. */
bool __efistub_seedbox_vm_notify(struct virtqueue *vq);
struct clock_event_device;
/* seedbox.c: the clockevent's set_next_event when the host lets it arm in
 * the page, and its installation (from the clock fast path). */
int __efistub_seedbox_next_event(unsigned long delta, struct clock_event_device *dev);
void __efistub_seedbox_timer_install(void);
#endif
