/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * What a fix hands the engine. The forge writes one table of these per fix; the
 * engine reads it and never the other way round.
 */
#ifndef HOTFIX_H
#define HOTFIX_H

#include <linux/list.h>
#include <linux/module.h>
#include <linux/types.h>

#define HOTFIX_JUMP 5

/* One function of the running kernel, and the function that takes its place. */
struct hotfix_func {
	const char *name;
	unsigned long old, old_end;	/* its body as the kernel was linked */
	unsigned long cold, cold_end;	/* the part the compiler moved away, or 0 */
	void *new;
	u32 at;				/* where the jump goes: past an endbr64, or 0 */
	u32 len;			/* bytes of the body the kernel must still have */
	const u8 *code;			/* those bytes as the kernel was built */
	const u8 *own;			/* 1 where the kernel rewrites itself as it runs */

	/* the engine's own */
	u8 was[HOTFIX_JUMP], jump[HOTFIX_JUMP];
};

/*
 * A number the kernel wrote into its own code as it started, out of a variable
 * that does not change after. New code has a hole there for the engine to fill.
 */
struct hotfix_constant {
	void *place;
	const void *from;
	size_t bytes;
};

struct hotfix {
	const char *name;
	struct module *module;
	struct hotfix_func *funcs;
	unsigned int count;
	const struct hotfix_constant *constants;
	unsigned int nr_constants;

	/* the engine's own */
	struct list_head all;
	bool on;
	enum { HOTFIX_STAYS, HOTFIX_COMES, HOTFIX_GOES } move;
};

/* Makes a fix known. It changes nothing until /proc/hotfix is told to. */
int hotfix_know_1(struct hotfix *fix);

#endif
