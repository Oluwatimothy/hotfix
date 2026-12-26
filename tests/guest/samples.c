// SPDX-License-Identifier: Apache-2.0
/*
 * samples SECONDS CYCLES: has every processor interrupted by its performance counter each so many cycles, in a way that
 * nothing in the kernel can hold off, and says how much was sampled. For changing the code that such an interrupt runs.
 * SIGTERM has it end sooner.
 * Below some 50,000 cycles there may be no time left for anything else.
 */
#include <linux/perf_event.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t over;

static void end(int signal)
{
	(void)signal;
	over = 1;
}

int main(int argc, char **argv)
{
	long cpus = sysconf(_SC_NPROCESSORS_ONLN), page = sysconf(_SC_PAGESIZE), until = argc > 1 ? atol(argv[1]) : 10;
	struct perf_event_attr attr = {
		.type = PERF_TYPE_HARDWARE,
		.size = sizeof(attr),
		.config = PERF_COUNT_HW_CPU_CYCLES,
		.sample_period = argc > 2 ? atol(argv[2]) : 200000,
		.sample_type = PERF_SAMPLE_IP | PERF_SAMPLE_TID | PERF_SAMPLE_CALLCHAIN,
		.exclude_hv = 1,
	};
	struct perf_event_mmap_page *rings[256];
	unsigned long long all = 0, seen[256] = {0};
	time_t last = time(NULL) + until;

	/* What it starts is ended with it, and nobody else is. */
	setpgid(0, 0);
	signal(SIGTERM, end);
	for (int cpu = 0; cpu < cpus && cpu < 256; cpu++) {
		int event = syscall(SYS_perf_event_open, &attr, -1, cpu, -1, 0);

		if (event < 0) {
			perror("no counter");
			return 1;
		}
		rings[cpu] = mmap(NULL, 65 * page, PROT_READ | PROT_WRITE, MAP_SHARED, event, 0);
		if (rings[cpu] == MAP_FAILED) {
			perror("no ring");
			return 1;
		}
		if (!fork()) {
			signal(SIGTERM, SIG_DFL);
			for (;;)
				;
		}
	}
	while (!over && time(NULL) < last) {
		usleep(2000);
		for (int cpu = 0; cpu < cpus && cpu < 256; cpu++) {
			unsigned long long head = __atomic_load_n(&rings[cpu]->data_head, __ATOMIC_ACQUIRE);

			all += head - seen[cpu];
			seen[cpu] = head;
			__atomic_store_n(&rings[cpu]->data_tail, head, __ATOMIC_RELEASE);
		}
	}
	printf("%llu bytes of samples\n", all);
	fflush(stdout);
	return kill(0, 15);
}
