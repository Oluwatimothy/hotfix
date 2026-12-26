// SPDX-License-Identifier: GPL-2.0-only
/*
 * hotfix: replaces functions of a running kernel that was built with neither
 * livepatch nor ftrace.
 *
 * A move turns some fixes on and others off, all in one instant or not at all:
 *
 *   1. Every function to be replaced is compared, byte for byte, with the
 *      kernel the fix was made for.
 *   2. Every task's stack is walked while the machine runs on. A task that is
 *      inside a function about to change is let out of the kernel and stopped
 *      at the door: it goes on once the move is made. One that sleeps in there
 *      is woken for it, as if by a signal. If one cannot be woken, nothing is
 *      changed, and it is named.
 *   3. The processors are stopped together. Only tasks that ran since step 2
 *      are walked again, so the stop is short however many tasks there are.
 *      If one of them is inside after all, nothing is written and it starts over.
 *   4. The first five bytes of each function become a jump, behind a breakpoint
 *      while they are written: there is one kind of interrupt that nothing
 *      holds off. Then the processors go on.
 *
 * A fix is never unloaded: once off, its code stays where a pointer to it may
 * still be. /proc/hotfix is the whole interface.
 */
#define pr_fmt(fmt) "hotfix: " fmt

#include <linux/bsearch.h>
#include <linux/capability.h>
#include <linux/cpu.h>
#include <linux/delay.h>
#include <linux/kdebug.h>
#include <linux/kernel.h>
#include <linux/ktime.h>
#include <linux/memory.h>
#include <linux/mm.h>
#include <linux/mutex.h>
#include <linux/pid.h>
#include <linux/preempt.h>
#include <linux/proc_fs.h>
#include <linux/sched/signal.h>
#include <linux/sched/task.h>
#include <linux/sched/task_stack.h>
#include <linux/seq_file.h>
#include <linux/slab.h>
#include <linux/sort.h>
#include <linux/stacktrace.h>
#include <linux/stop_machine.h>
#include <linux/string.h>
#include <linux/task_work.h>
#include <linux/uaccess.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <asm/sync_core.h>
#include <asm/text-patching.h>

#include "hotfix.h"

#define ENGINE 1
#define SAYS_MOST 65536		/* the longest move that can be asked for */
#define WAIT_MOST 60000		/* ms */
#define NAMED_MOST 8		/* tasks in the way that are named */
#define KEPT_MOST 512		/* tasks kept at the door at a time */
#define SHUT_FIRST 20		/* ms the door is shut for the first time */
#define SHUT_MOST 320		/* and at most, where tasks wait long for a processor */
#define WAKE_AFTER 1		/* ms a task may take to leave before it is woken */
#define ASLEEP_AFTER 5		/* ms after which one still asleep is taken to stay so */

static DEFINE_MUTEX(lock);
static LIST_HEAD(fixes);
static struct proc_dir_entry *file;
static struct workqueue_struct *worker;

/* Code that no task may be inside of when a move is made. */
struct span {
	unsigned long from, to;
};

/* Five bytes to write, the five that must be there first, and where to send
 * whoever comes by between the two. */
struct poke {
	u8 *at;
	const u8 *from, *to;
	void *by;
};

/* A task, and how often it had been switched away from when it was asleep and
 * in nobody's way: if that has not moved, it has not run. Or else RAN. */
struct seen {
	struct task_struct *task;
	unsigned long switches;
};

#define RAN ULONG_MAX

struct in_the_way {
	pid_t pid;
	char comm[TASK_COMM_LEN];
	unsigned long where;	/* 0: its stack could not be read for certain */
};

struct move {
	struct span *spans;
	unsigned int nr_spans;
	struct poke *pokes;
	unsigned int nr_pokes;

	struct seen *seen;
	unsigned int nr_seen, room;

	atomic_t arrived, forgot;
	int step, result;
	bool done, touched;

	struct in_the_way named[NAMED_MOST];
	unsigned int nr_in_the_way;

	struct task_struct *inside[KEPT_MOST], *kept[KEPT_MOST];
	unsigned int nr_inside, nr_kept;

	unsigned int tasks, walked, tries, most_kept, came_by;
	bool woke;
	s64 stopped_ns, shut_ns;
};

/* What the last move came to, for whoever reads /proc/hotfix. */
static struct {
	bool any;
	int result;
	char why[160];
	struct in_the_way named[NAMED_MOST];
	unsigned int nr_in_the_way, tasks, walked, tries, most_kept, came_by;
	bool woke;
	s64 stopped_ns, shut_ns;
} last;

static __printf(1, 2) void because(const char *fmt, ...)
{
	va_list args;

	va_start(args, fmt);
	vscnprintf(last.why, sizeof(last.why), fmt, args);
	va_end(args);
}

/* ------------------------------------------------------------------ stacks */

static int span_order(const void *a, const void *b)
{
	const struct span *x = a, *y = b;

	return x->from < y->from ? -1 : x->from > y->from;
}

/*
 * What a stack holds is mostly return addresses, and one may point just past
 * the last call of a function that never returns: a span takes its end in.
 */
static int span_find(const void *key, const void *element)
{
	unsigned long address = *(const unsigned long *)key;
	const struct span *span = element;

	if (address < span->from)
		return -1;
	return address > span->to;
}

struct walk {
	const struct move *move;
	unsigned long where;
};

static bool step(void *cookie, unsigned long address)
{
	struct walk *walk = cookie;

	if (!bsearch(&address, walk->move->spans, walk->move->nr_spans, sizeof(struct span),
		     span_find))
		return true;
	walk->where = address;
	return false;
}

enum found { CLEAR, INSIDE, UNSURE };

static enum found look(const struct move *move, struct task_struct *task, unsigned long *where)
{
	struct walk walk = { .move = move };
	int unreliable;

	if (!try_get_task_stack(task))
		return CLEAR;	/* it has exited */
	unreliable = arch_stack_walk_reliable(step, &walk, task);
	put_task_stack(task);
	*where = walk.where;
	if (walk.where)
		return INSIDE;
	return unreliable ? UNSURE : CLEAR;
}

/* Also runs with every processor stopped: counting a reference is all it does. */
static void name(struct move *move, struct task_struct *task, unsigned long where)
{
	struct in_the_way *named;

	if (move->nr_inside < KEPT_MOST && !is_idle_task(task))
		move->inside[move->nr_inside++] = get_task_struct(task);
	if (move->nr_in_the_way++ >= NAMED_MOST)
		return;
	named = &move->named[move->nr_in_the_way - 1];
	named->pid = task_pid_nr(task);
	named->where = where;
	memcpy(named->comm, task->comm, TASK_COMM_LEN);
}

static unsigned long switches(struct task_struct *task)
{
	return READ_ONCE(task->nvcsw) + READ_ONCE(task->nivcsw);
}

/* ------------------------------------------------- while the machine runs on */

static void forget_seen(struct move *move)
{
	while (move->nr_seen)
		put_task_struct(move->seen[--move->nr_seen].task);
}

static void forget_inside(struct move *move)
{
	while (move->nr_inside)
		put_task_struct(move->inside[--move->nr_inside]);
	move->nr_in_the_way = 0;
}

static int make_room(struct move *move)
{
	struct task_struct *process, *task;
	unsigned int count = 0;

	rcu_read_lock();
	for_each_process_thread(process, task)
		count++;
	rcu_read_unlock();
	count += count / 8 + 64;
	if (count <= move->room)
		return 0;
	kvfree(move->seen);
	move->room = 0;
	move->seen = kvmalloc_array(count, sizeof(*move->seen), GFP_KERNEL);
	if (!move->seen)
		return -ENOMEM;
	move->room = count;
	return 0;
}

/* Walks every sleeping task's stack, and keeps hold of every task there is. One
 * that runs meanwhile is walked in the stop. */
static int survey(struct move *move)
{
	struct task_struct *process, *task;
	unsigned long before, where;
	enum found found;
	int error;

	forget_seen(move);
	error = make_room(move);
	if (error)
		return error;
	forget_inside(move);
	rcu_read_lock();
	for_each_process_thread(process, task) {
		if (task == current)
			continue;
		if (move->nr_seen == move->room)
			break;
		before = RAN;
		if (!READ_ONCE(task->on_cpu)) {
			before = switches(task);
			smp_rmb();	/* the count before the stack it vouches for */
			found = look(move, task, &where);
			smp_rmb();	/* and the stack before the count is read again */
			if (found == INSIDE)
				name(move, task, where);
			if (found != CLEAR || READ_ONCE(task->on_cpu) || switches(task) != before)
				before = RAN;
		}
		get_task_struct(task);
		move->seen[move->nr_seen++] = (struct seen){ task, before };
	}
	rcu_read_unlock();
	return 0;
}

/* --------------------------------------------- with every processor stopped */

static bool clear_of(struct move *move, struct task_struct *task)
{
	unsigned long where = 0;

	move->walked++;
	if (look(move, task, &where) == CLEAR)
		return true;
	name(move, task, where);
	return false;
}

/*
 * Goes on in what the survey saw, up to `to`. A task that exits is off the list
 * for a while before it has stopped running, so those that have left it since
 * are looked at too. One that had left it before the survey is seen by nobody:
 * it may finish what it is in of the old code, as nothing calls it again.
 */
static unsigned int pass(struct move *move, unsigned int from, unsigned int to)
{
	struct seen *seen;

	for (; from < to; from++) {
		seen = &move->seen[from];
		if (!pid_alive(seen->task) && READ_ONCE(seen->task->__state) != TASK_DEAD &&
		    switches(seen->task) != seen->switches)
			clear_of(move, seen->task);
	}
	return to;
}

/*
 * Nothing but the stoppers is on a processor now, so a task whose count is the
 * one it was seen with has slept all along: its stack is the one walked then.
 * The task list keeps its order, new tasks at its end, so the two are read
 * side by side.
 */
static int nobody_inside(struct move *move)
{
	struct task_struct *process, *task;
	unsigned int cpu, next = 0, ahead;

	move->tasks = move->walked = 0;
	for_each_process_thread(process, task) {
		move->tasks++;
		for (ahead = next; ahead < move->nr_seen && !pid_alive(move->seen[ahead].task);)
			ahead++;
		next = pass(move, next, ahead);
		for (; ahead < move->nr_seen && ahead < next + 16; ahead++)
			if (move->seen[ahead].task == task)
				break;
		if (ahead < move->nr_seen && move->seen[ahead].task == task) {
			next = pass(move, next, ahead) + 1;
			if (switches(task) == move->seen[ahead].switches)
				continue;
		}
		clear_of(move, task);
	}
	pass(move, next, move->nr_seen);
	for_each_online_cpu(cpu)
		clear_of(move, idle_task(cpu));
	return move->nr_in_the_way ? -EBUSY : 0;
}

/*
 * One kind of interrupt cannot be held off, and what it runs may be what is
 * written just then. So the bytes go in as they do in a kernel that runs on: a
 * breakpoint in place of the first, then the others, then the first. After each
 * step every processor forgets what it has fetched. Whoever comes by meanwhile
 * traps, and is sent on by came_by().
 */
static struct move *writing;

static int poke_order(const void *a, const void *b)
{
	const struct poke *x = a, *y = b;

	return x->at < y->at ? -1 : x->at > y->at;
}

static int came_by(struct notifier_block *unused, unsigned long what, void *data)
{
	struct pt_regs *regs = ((struct die_args *)data)->regs;
	struct move *move = READ_ONCE(writing);
	struct poke *poke, key;

	if (what != DIE_INT3 || !move || user_mode(regs))
		return NOTIFY_DONE;
	key.at = (u8 *)regs->ip - INT3_INSN_SIZE;
	poke = bsearch(&key, move->pokes, move->nr_pokes, sizeof(key), poke_order);
	if (!poke)
		return NOTIFY_DONE;
	regs->ip = (unsigned long)poke->by;
	move->came_by++;
	return NOTIFY_STOP;
}

static struct notifier_block traps = { .notifier_call = came_by, .priority = INT_MAX - 1 };

/* An interrupt that is in the middle of the bytes returns before its processor
 * answers this. */
static void all_forget(struct move *move)
{
	atomic_set(&move->forgot, 1);
	smp_store_release(&move->step, move->step + 1);
	sync_core();
	while (atomic_read(&move->forgot) < num_online_cpus())
		cpu_relax();
}

static int write_all(struct move *move)
{
	static const u8 trap = INT3_INSN_OPCODE;
	unsigned int i;
	int error = nobody_inside(move);

	if (error)
		return error;
	for (i = 0; i < move->nr_pokes; i++)
		if (memcmp(move->pokes[i].at, move->pokes[i].from, HOTFIX_JUMP))
			return -EUCLEAN;
	WRITE_ONCE(writing, move);
	for (i = 0; i < move->nr_pokes; i++)
		text_poke(move->pokes[i].at, &trap, 1);
	all_forget(move);
	for (i = 0; i < move->nr_pokes; i++)
		text_poke(move->pokes[i].at + 1, move->pokes[i].to + 1, HOTFIX_JUMP - 1);
	all_forget(move);
	for (i = 0; i < move->nr_pokes; i++)
		text_poke(move->pokes[i].at, move->pokes[i].to, 1);
	all_forget(move);
	WRITE_ONCE(writing, NULL);
	return 0;
}

/* The first here does the work, once all the others are here as well and run
 * nothing but this. */
static int stopped(void *data)
{
	struct move *move = data;
	int step = 0, now;

	if (atomic_inc_return(&move->arrived) == 1) {
		while (atomic_read(&move->arrived) < num_online_cpus())
			cpu_relax();
		move->result = write_all(move);
		smp_store_release(&move->done, true);
		return 0;
	}
	while (!smp_load_acquire(&move->done)) {
		now = smp_load_acquire(&move->step);
		if (now != step) {
			step = now;
			sync_core();
			atomic_inc(&move->forgot);
		}
		cpu_relax();
	}
	return 0;
}

/*
 * Once a machine has been captured, or has come out of its sleep, the first
 * write to a page waits for the host, some 70 us each time. So each page that
 * is about to be written to gets one of its own bytes written over itself while
 * the machine still runs on: whoever runs that code sees no difference.
 */
static void touch(struct move *move)
{
	unsigned long page = 0;
	unsigned int i, end;
	u8 *at, byte;

	for (i = 0; i < move->nr_pokes; i++)
		for (end = 0; end < HOTFIX_JUMP; end += HOTFIX_JUMP - 1) {
			at = move->pokes[i].at + end;
			if (PFN_DOWN((unsigned long)at) == page)
				continue;
			page = PFN_DOWN((unsigned long)at);
			byte = READ_ONCE(*at);
			text_poke(at, &byte, 1);
			cond_resched();
		}
	WRITE_ONCE(writing, NULL);
	move->touched = true;
}

static int stop_and_write(struct move *move)
{
	ktime_t began;

	atomic_set(&move->arrived, 0);
	move->step = 0;
	move->done = false;
	cpus_read_lock();
	mutex_lock(&text_mutex);
	if (!move->touched)
		touch(move);
	/* A processor stands still from when it is told to until the last of them
	 * is through. From here to there is a little longer than any of them did. */
	began = ktime_get();
	stop_machine_cpuslocked(stopped, move, cpu_online_mask);
	move->stopped_ns = max(move->stopped_ns, ktime_to_ns(ktime_sub(ktime_get(), began)));
	mutex_unlock(&text_mutex);
	cpus_read_unlock();
	return move->result;
}

/* ---------------------------------------------------------------- the door */

static DECLARE_WAIT_QUEUE_HEAD(door);
static bool shut;

/*
 * Run by a task on its way out of the kernel, where it holds nothing. This is
 * the engine's code, which stays, so it does no harm to one that comes late.
 */
static void at_the_door(struct callback_head *work)
{
	kfree(work);
	if (!(current->flags & PF_EXITING))
		wait_event_killable_timeout(door, !READ_ONCE(shut), msecs_to_jiffies(SHUT_MOST));
}

/*
 * Has the tasks that were found inside stop at the door as they leave. Left to
 * itself, a task that is busy in there leaves soon enough but is back before
 * the others are out. One that is asleep in there does not leave at all unless
 * it is woken, as livepatch wakes it: it looks as if a signal came, so an
 * interruptible system call is left and begun again.
 *
 * Says whether anybody inside may still leave.
 */
static bool keep_out(struct move *move, bool wake)
{
	struct callback_head *work;
	struct task_struct *task;
	bool leaving = false;
	unsigned int i, k;

	for (i = 0; i < move->nr_inside; i++) {
		task = move->inside[i];
		leaving |= task_is_running(task);
		if (wake) {
			move->woke = true;
			if (task->flags & PF_KTHREAD)
				wake_up_state(task, TASK_INTERRUPTIBLE);
			else
				set_notify_signal(task);
		}
		if (task->flags & PF_KTHREAD)
			continue;
		for (k = 0; k < move->nr_kept && move->kept[k] != task; k++)
			;
		if (k < move->nr_kept || k == KEPT_MOST)
			continue;
		leaving = true;
		work = kmalloc(sizeof(*work), GFP_KERNEL);
		if (!work)
			break;
		init_task_work(work, at_the_door);
		if (task_work_add(task, work, TWA_RESUME)) {
			kfree(work);	/* it is exiting, which takes it out too */
			continue;
		}
		move->kept[move->nr_kept++] = get_task_struct(task);
	}
	move->most_kept = max(move->most_kept, move->nr_kept);
	return leaving;
}

/* One time the door is shut: as soon as nobody is inside, the move is made. */
static int with_the_door_shut(struct move *move, unsigned int *shut_ms)
{
	struct callback_head *work;
	struct task_struct *task;
	bool leaving = false;
	ktime_t began = 0;
	s64 ms;
	int error;

	WRITE_ONCE(shut, true);
	for (;;) {
		move->tries++;
		error = survey(move);
		if (!error)
			error = move->nr_in_the_way ? -EBUSY : stop_and_write(move);
		if (error != -EBUSY)
			break;
		if (!began)
			began = ktime_get();
		ms = ktime_ms_delta(ktime_get(), began);
		leaving = keep_out(move, ms >= WAKE_AFTER);
		/* Nobody is kept waiting for a task that will not leave. */
		if (ms >= *shut_ms || (ms >= ASLEEP_AFTER && !leaving))
			break;
		usleep_range(50, 150);
	}
	WRITE_ONCE(shut, false);
	wake_up_all(&door);
	if (move->nr_kept)
		move->shut_ns = max(move->shut_ns, ktime_to_ns(ktime_sub(ktime_get(), began)));
	while (move->nr_kept) {
		task = move->kept[--move->nr_kept];
		/* One that has not come to the door by now need not any more. */
		work = task_work_cancel_func(task, at_the_door);
		kfree(work);
		put_task_struct(task);
	}
	/* They were leaving, but had to wait for a processor to do it on. */
	if (leaving)
		*shut_ms = min(*shut_ms * 2, SHUT_MOST);
	return error;
}

static int make(struct move *move, unsigned int wait_ms)
{
	ktime_t end = ktime_add_ms(ktime_get(), wait_ms);
	unsigned int pause = 1, shut_ms = SHUT_FIRST;
	int error;

	for (;;) {
		error = with_the_door_shut(move, &shut_ms);
		if (error != -EBUSY || ktime_after(ktime_get(), end))
			return error;
		msleep(pause);
		pause = min(pause * 2, 50U);
	}
}

/* -------------------------------------------------------- what a move writes */

static struct hotfix *fix_named(const char *named)
{
	struct hotfix *fix;

	list_for_each_entry(fix, &fixes, all)
		if (!strcmp(fix->name, named))
			return fix;
	return NULL;
}

static struct hotfix_func *func_at(struct hotfix *fix, unsigned long old)
{
	unsigned int i;

	for (i = 0; i < fix->count; i++)
		if (fix->funcs[i].old == old)
			return &fix->funcs[i];
	return NULL;
}

/* Is this still the function the fix was made for? Where a leaving fix has its
 * jump, the bytes under the jump are the ones that count. */
static bool as_built(const struct hotfix_func *func, const struct hotfix_func *under)
{
	const u8 *now = (const u8 *)func->old;
	unsigned int i;
	u8 byte;

	for (i = 0; i < func->len; i++) {
		byte = now[i];
		if (under && i >= under->at && i < under->at + HOTFIX_JUMP) {
			if (byte != under->jump[i - under->at])
				return false;
			byte = under->was[i - under->at];
		}
		if (byte != func->code[i] && !func->own[i])
			return false;
	}
	return true;
}

/* A function comes: over the kernel's own code, or over a fix that leaves. */
static int plan_coming(struct move *move, struct hotfix *fix, struct hotfix_func *func)
{
	struct hotfix_func *under = NULL, *same;
	u8 *at = (u8 *)func->old + func->at;
	struct hotfix *other;

	list_for_each_entry(other, &fixes, all) {
		same = other == fix ? NULL : func_at(other, func->old);
		if (!same)
			continue;
		if (other->move == HOTFIX_COMES || (other->on && other->move == HOTFIX_STAYS)) {
			because("%s and %s both replace %s: one fix has to be made of the two",
				other->name, fix->name, func->name);
			return -EEXIST;
		}
		if (other->on)
			under = same;
	}
	if (!as_built(func, under)) {
		because("%s is not the code %s was made for", func->name, fix->name);
		return -EUCLEAN;
	}
	memcpy(func->was, under ? under->was : at, HOTFIX_JUMP);
	__text_gen_insn(func->jump, JMP32_INSN_OPCODE, at, func->new, HOTFIX_JUMP);
	move->pokes[move->nr_pokes++] = (struct poke){ at, under ? under->jump : func->was,
						       func->jump, func->new };
	move->spans[move->nr_spans++] = (struct span){ func->old, func->old_end };
	if (func->cold)
		move->spans[move->nr_spans++] = (struct span){ func->cold, func->cold_end };
	return 0;
}

/* A function goes: the kernel's own code is put back, unless another fix that
 * comes in the same move writes its jump there. */
static void plan_going(struct move *move, struct hotfix_func *func)
{
	struct hotfix *other;

	list_for_each_entry(other, &fixes, all)
		if (other->move == HOTFIX_COMES && func_at(other, func->old))
			return;
	move->pokes[move->nr_pokes++] = (struct poke){ (u8 *)func->old + func->at, func->jump,
						       func->was, func->new };
}

static int plan(struct move *move)
{
	unsigned int i, funcs = 0, moving = 0;
	const struct module_memory *text;
	struct hotfix *fix;
	int error;

	list_for_each_entry(fix, &fixes, all) {
		if (fix->move == HOTFIX_STAYS)
			continue;
		funcs += fix->count;
		moving++;
	}
	move->spans = kvcalloc(2 * funcs + moving, sizeof(*move->spans), GFP_KERNEL);
	move->pokes = kvcalloc(funcs, sizeof(*move->pokes), GFP_KERNEL);
	if (!move->spans || !move->pokes)
		return -ENOMEM;

	/* What leaves is read before what comes writes over func->was. */
	list_for_each_entry(fix, &fixes, all) {
		if (fix->move != HOTFIX_GOES)
			continue;
		for (i = 0; i < fix->count; i++)
			plan_going(move, &fix->funcs[i]);
		text = &fix->module->mem[MOD_TEXT];
		move->spans[move->nr_spans++] = (struct span){
			(unsigned long)text->base, (unsigned long)text->base + text->size
		};
	}
	list_for_each_entry(fix, &fixes, all)
		for (i = 0; fix->move == HOTFIX_COMES && i < fix->count; i++) {
			error = plan_coming(move, fix, &fix->funcs[i]);
			if (error)
				return error;
		}
	sort(move->spans, move->nr_spans, sizeof(*move->spans), span_order, NULL);
	sort(move->pokes, move->nr_pokes, sizeof(*move->pokes), poke_order, NULL);
	return 0;
}

/* ------------------------------------------------------------- being asked to */

static struct {
	char says[SAYS_MOST];
	struct work_struct work;
	bool busy;
} asked;

/* "[wait=MS] +FIX -FIX ...": what is said twice or is so already is fine. */
static int understand(char *says, unsigned int *wait_ms)
{
	struct hotfix *fix;
	char *word;

	list_for_each_entry(fix, &fixes, all)
		fix->move = HOTFIX_STAYS;
	while ((word = strsep(&says, " \t\n"))) {
		if (!*word)
			continue;
		if (str_has_prefix(word, "wait=")) {
			if (kstrtouint(word + 5, 10, wait_ms) || *wait_ms > WAIT_MOST) {
				because("%s is not a wait of at most %u ms", word, WAIT_MOST);
				return -EINVAL;
			}
			continue;
		}
		if (*word != '+' && *word != '-') {
			because("%s is not understood", word);
			return -EINVAL;
		}
		fix = fix_named(word + 1);
		if (!fix) {
			because("there is no fix %s", word + 1);
			return -ENOENT;
		}
		fix->move = (*word == '+') == fix->on ? HOTFIX_STAYS :
			    *word == '+' ? HOTFIX_COMES : HOTFIX_GOES;
	}
	return 0;
}

static void remember(const struct move *move, int result)
{
	last.any = true;
	last.result = result;
	last.nr_in_the_way = result == -EBUSY ? move->nr_in_the_way : 0;
	memcpy(last.named, move->named, sizeof(last.named));
	last.tasks = move->tasks;
	last.walked = move->walked;
	last.tries = move->tries;
	last.most_kept = move->most_kept;
	last.shut_ns = move->shut_ns;
	last.woke = move->woke;
	last.came_by = move->came_by;
	last.stopped_ns = move->stopped_ns;
}

static void work(struct work_struct *unused)
{
	unsigned int wait_ms = 1000, came = 0, went = 0;
	struct move *move;
	struct hotfix *fix;
	int error;

	mutex_lock(&lock);
	last.why[0] = 0;
	move = kvzalloc(sizeof(*move), GFP_KERNEL);
	if (!move) {
		last.any = true;
		last.result = -ENOMEM;
		goto out;
	}
	error = understand(asked.says, &wait_ms);
	/* Where a task may lose its processor between any two instructions, one
	 * that is on its way out and off the list may be in the five bytes. */
	if (!error && preempt_model_preemptible()) {
		because("this kernel may preempt itself anywhere");
		error = -EOPNOTSUPP;
	}
	if (!error)
		error = plan(move);
	if (!error && move->nr_pokes)
		error = make(move, wait_ms);
	if (error == -EBUSY)
		because("tasks are inside the functions to be changed");
	else if (error == -EUCLEAN && !last.why[0])
		because("the code changed as it was about to be written");
	list_for_each_entry(fix, &fixes, all) {
		if (!error && fix->move != HOTFIX_STAYS) {
			fix->on = fix->move == HOTFIX_COMES;
			(*(fix->on ? &came : &went))++;
		}
		fix->move = HOTFIX_STAYS;
	}
	/* One line, however many there are: where the console is a serial port, each
	 * character holds this processor for some 20 us. */
	if (error)
		pr_warn("nothing changed: %s (%d)\n", last.why, error);
	else if (came || went)
		pr_info("%u put in, %u taken out, in %lld us\n", came, went,
			div_s64(move->stopped_ns, 1000));
	remember(move, error);
	forget_seen(move);
	forget_inside(move);
	kvfree(move->seen);
	kvfree(move->spans);
	kvfree(move->pokes);
	kvfree(move);
out:
	mutex_unlock(&lock);
	smp_store_release(&asked.busy, false);
}

/*
 * The move is made by a worker, after this has returned: whoever asks is then
 * not inside write(2) itself, which a fix may replace too. The answer is read
 * from the same file.
 */
static ssize_t ask(struct file *unused, const char __user *from, size_t count, loff_t *at)
{
	if (!capable(CAP_SYS_MODULE))
		return -EPERM;
	if (count >= SAYS_MOST)
		return -E2BIG;
	if (cmpxchg(&asked.busy, false, true))
		return -EBUSY;
	if (copy_from_user(asked.says, from, count)) {
		smp_store_release(&asked.busy, false);
		return -EFAULT;
	}
	asked.says[count] = 0;
	queue_work(worker, &asked.work);
	return count;
}

/* ------------------------------------------------------------------ answering */

static int tell(struct seq_file *to, void *unused)
{
	const struct hotfix_func *func;
	const struct hotfix *fix;
	unsigned int i;
	bool there;

	if (smp_load_acquire(&asked.busy) || !mutex_trylock(&lock)) {
		seq_puts(to, "moving\n");
		return 0;
	}
	seq_printf(to, "engine %d\n", ENGINE);
	if (last.any) {
		seq_printf(to,
			   "last %d stopped_ns=%lld tasks=%u walked=%u tries=%u kept=%u kept_ns=%lld woke=%d came_by=%u\n",
			   last.result, last.stopped_ns, last.tasks, last.walked, last.tries,
			   last.most_kept, last.shut_ns, last.woke, last.came_by);
		if (last.why[0])
			seq_printf(to, "why %s\n", last.why);
		for (i = 0; i < min(last.nr_in_the_way, NAMED_MOST); i++) {
			seq_printf(to, "inside %d %ps ", last.named[i].pid,
				   (void *)last.named[i].where);
			/* A task calls itself what it likes. */
			seq_escape_str(to, last.named[i].comm, ESCAPE_SPACE | ESCAPE_SPECIAL, "\n\\");
			seq_putc(to, '\n');
		}
	}
	list_for_each_entry(fix, &fixes, all) {
		seq_printf(to, "fix %s %s\n", fix->name, fix->on ? "on" : "off");
		for (i = 0; i < fix->count; i++) {
			func = &fix->funcs[i];
			/* What is in the kernel's text now, not what was written once. */
			there = !memcmp((u8 *)func->old + func->at, func->jump, HOTFIX_JUMP);
			seq_printf(to, "func %s %s\n", func->name,
				   !fix->on ? "off" : there ? "on" : "lost");
		}
	}
	mutex_unlock(&lock);
	return 0;
}

static int open(struct inode *inode, struct file *opened)
{
	return single_open_size(opened, tell, NULL, 4 * PAGE_SIZE);
}

static const struct proc_ops operations = {
	.proc_open = open,
	.proc_read = seq_read,
	.proc_lseek = seq_lseek,
	.proc_release = single_release,
	.proc_write = ask,
};

int hotfix_know_1(struct hotfix *fix)
{
	const struct hotfix_constant *constant;
	unsigned int i;
	int error = 0;

	mutex_lock(&lock);
	if (fix_named(fix->name)) {
		error = -EEXIST;
	} else {
		/* Nothing runs this code yet, so it can be written to as it is. */
		mutex_lock(&text_mutex);
		for (i = 0; i < fix->nr_constants; i++) {
			constant = &fix->constants[i];
			text_poke(constant->place, constant->from, constant->bytes);
		}
		mutex_unlock(&text_mutex);
		smp_text_poke_sync_each_cpu();
		__module_get(fix->module);
		list_add_tail(&fix->all, &fixes);
	}
	mutex_unlock(&lock);
	return error;
}
EXPORT_SYMBOL_GPL(hotfix_know_1);

static int __init begin(void)
{
	INIT_WORK(&asked.work, work);
	/* Of high priority: whoever keeps a processor busy may be in the way. */
	worker = alloc_workqueue("hotfix", WQ_UNBOUND | WQ_HIGHPRI, 1);
	if (!worker)
		return -ENOMEM;
	file = proc_create("hotfix", 0600, NULL, &operations);
	if (!file) {
		destroy_workqueue(worker);
		return -ENOMEM;
	}
	register_die_notifier(&traps);
	pr_info("engine %d is ready\n", ENGINE);
	return 0;
}
module_init(begin);

/* No module_exit: what a fix replaced relies on the engine for good. */
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Replaces functions of a running kernel, all at once or not at all");
