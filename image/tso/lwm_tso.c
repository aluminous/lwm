// SPDX-License-Identifier: GPL-2.0-only
/*
 * lwm_tso: x86 memory ordering for the threads that ask for it.
 *
 * Apple's cores can run a thread with x86's stronger memory ordering (TSO),
 * controlled by ACTLR_EL1.EnTSO. An x86 emulator such as FEX is much faster
 * with it, because it no longer needs a barrier around memory accesses. Asahi
 * Linux carries a kernel patch with a prctl for this; Fedora's kernel doesn't
 * have it, so this module adds the same prctl:
 *
 *	prctl(PR_GET_MEM_MODEL, 0, 0, 0, 0)	returns the model of the thread
 *	prctl(PR_SET_MEM_MODEL, model, 0, 0, 0)
 *
 * As in Asahi's patch, clone() and fork() inherit the model and execve() goes
 * back to the default. Without the module both calls fail with EINVAL and FEX
 * uses barriers, so refusing to load is always safe. Half working isn't, and
 * neither is unloading: emulators that were promised TSO would silently
 * compute wrong results. So init undoes everything if any step fails, and
 * there is no exit function.
 *
 * The model is a bit in the thread's thread_info.flags. fork copies the flags
 * with the rest of the task_struct, so a child can't miss it, and there is
 * nothing to allocate, free or clean up on exit. arm64 uses the bits up to 31
 * and the kernel's entry code ignores the others; build.sh checks that the
 * kernel being built for hasn't started to use this one.
 */
#define pr_fmt(fmt) KBUILD_MODNAME ": " fmt

#include <linux/binfmts.h>
#include <linux/cpuhotplug.h>
#include <linux/irqflags.h>
#include <linux/kprobes.h>
#include <linux/module.h>
#include <linux/percpu.h>
#include <linux/preempt.h>
#include <linux/sched.h>
#include <linux/thread_info.h>
#include <linux/tracepoint.h>
#include <asm/barrier.h>
#include <asm/cputype.h>
#include <asm/ptrace.h>
#include <asm/sysreg.h>

#define PR_GET_MEM_MODEL		0x6d4d444c
#define PR_SET_MEM_MODEL		0x4d4d444c
#define PR_SET_MEM_MODEL_DEFAULT	0
#define PR_SET_MEM_MODEL_TSO		1

#define TIF_LWM_TSO	63
#define ACTLR_ENTSO	BIT(1)

/*
 * What ACTLR_EL1 holds on this CPU. In a VM every access to the register traps
 * to the hypervisor and takes longer than the context switch around it, so it
 * is read once and then only written when the bit has to change.
 *
 * This relies on nothing else changing the register. A CPU going offline
 * resets it and comes back through cpu_check(); lwm's VMs have no CPU suspend.
 */
static DEFINE_PER_CPU(u64, cpu_actlr);

/* Call with preemption off. */
static void cpu_set_tso(bool on)
{
	u64 old = __this_cpu_read(cpu_actlr);
	u64 new = on ? old | ACTLR_ENTSO : old & ~ACTLR_ENTSO;

	if (new != old) {
		__this_cpu_write(cpu_actlr, new);
		write_sysreg(new, actlr_el1);
		isb();
	}
}

/* The flag and the register change together, or a switch in between undoes one. */
static void current_set_tso(bool on)
{
	preempt_disable();
	if (on)
		set_thread_flag(TIF_LWM_TSO);
	else
		clear_thread_flag(TIF_LWM_TSO);
	cpu_set_tso(on);
	preempt_enable();
}

/*
 * Runs on the switching CPU with interrupts off, just before it runs next.
 * Kernel threads and the idle task are fine with either model. Leaving it alone
 * for them saves two traps each time an emulated thread sleeps and wakes up.
 */
static void on_switch(void *data, bool preempt, struct task_struct *prev,
		      struct task_struct *next, unsigned int prev_state)
{
	if (!(next->flags & PF_KTHREAD))
		cpu_set_tso(test_tsk_thread_flag(next, TIF_LWM_TSO));
}

/* Runs once an exec can't fail any more, before the new program starts. */
static void on_exec(void *data, struct task_struct *task, pid_t old_pid,
		    struct linux_binprm *bprm)
{
	if (test_thread_flag(TIF_LWM_TSO))
		current_set_tso(false);
}

/*
 * Answers the two prctls and leaves the others to the kernel. In regs, x0 is
 * the argument of __arm64_sys_prctl: the registers of the calling thread.
 */
static int prctl_pre(struct kprobe *p, struct pt_regs *regs)
{
	const struct pt_regs *user = (const struct pt_regs *)regs->regs[0];
	const u64 *arg = user->regs;
	long ret;

	switch ((int)arg[0]) {
	case PR_GET_MEM_MODEL:
		if (arg[1] || arg[2] || arg[3] || arg[4])
			ret = -EINVAL;
		else
			ret = test_thread_flag(TIF_LWM_TSO) ?
				PR_SET_MEM_MODEL_TSO : PR_SET_MEM_MODEL_DEFAULT;
		break;
	case PR_SET_MEM_MODEL:
		ret = -EINVAL;
		if (arg[1] > PR_SET_MEM_MODEL_TSO || arg[2] || arg[3] || arg[4])
			break;
		current_set_tso(arg[1] == PR_SET_MEM_MODEL_TSO);
		ret = 0;
		break;
	default:
		return 0;
	}

	/* Return from __arm64_sys_prctl without running it. */
	regs->regs[0] = ret;
	instruction_pointer_set(regs, procedure_link_pointer(regs));
	/* The CPU still sees a call; with BTI it would fault at the return address. */
	regs->pstate &= ~PSR_BTYPE_MASK;
	return 1;
}
NOKPROBE_SYMBOL(prctl_pre);

static struct kprobe prctl_probe = {
	.symbol_name = "__arm64_sys_prctl",
	.pre_handler = prctl_pre,
};

/*
 * Checks that the switch exists and works. Runs on every CPU at load, and on
 * a CPU coming up later before it runs user threads; failing keeps it offline.
 */
static int cpu_check(unsigned int cpu)
{
	unsigned long flags;
	bool on, off;

	/* ACTLR_EL1 means something else on other vendors' cores. */
	if (read_cpuid_implementor() != ARM_CPU_IMP_APPLE)
		return -ENODEV;

	local_irq_save(flags);
	__this_cpu_write(cpu_actlr, read_sysreg(actlr_el1));
	cpu_set_tso(true);
	on = read_sysreg(actlr_el1) & ACTLR_ENTSO;
	cpu_set_tso(false);
	off = !(read_sysreg(actlr_el1) & ACTLR_ENTSO);
	local_irq_restore(flags);
	return on && off ? 0 : -EOPNOTSUPP;
}

/* Modules can't name these tracepoints directly, so look them up. */
static struct tracepoint *tp_switch, *tp_exec;

static void find_tracepoint(struct tracepoint *tp, void *data)
{
	if (!strcmp(tp->name, "sched_switch"))
		tp_switch = tp;
	else if (!strcmp(tp->name, "sched_process_exec"))
		tp_exec = tp;
}

static int __init lwm_tso_init(void)
{
	int state, ret;

	for_each_kernel_tracepoint(find_tracepoint, NULL);
	if (!tp_switch || !tp_exec)
		return -ENOENT;

	state = cpuhp_setup_state(CPUHP_AP_ONLINE_DYN, "lwm_tso:online",
				  cpu_check, NULL);
	if (state < 0)
		return state;
	ret = tracepoint_probe_register(tp_switch, on_switch, NULL);
	if (ret)
		goto err_cpuhp;
	ret = tracepoint_probe_register(tp_exec, on_exec, NULL);
	if (ret)
		goto err_switch;
	/* Last: no thread can ask for TSO until everything else is in place. */
	ret = register_kprobe(&prctl_probe);
	if (ret)
		goto err_exec;

	pr_info("x86 memory ordering available\n");
	return 0;

err_exec:
	tracepoint_probe_unregister(tp_exec, on_exec, NULL);
err_switch:
	tracepoint_probe_unregister(tp_switch, on_switch, NULL);
	tracepoint_synchronize_unregister();
err_cpuhp:
	cpuhp_remove_state(state);
	return ret;
}
module_init(lwm_tso_init);

MODULE_DESCRIPTION("Per-thread x86 memory ordering (TSO) on Apple CPUs");
MODULE_LICENSE("GPL");
