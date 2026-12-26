// SPDX-License-Identifier: Apache-2.0
/*
 * Keeps much of a kernel busy at once and checks every answer it gets: processes, pipes, files, memory, sockets of
 * several kinds, timers, keys. Whatever a fix breaks should show here as a wrong answer, and not only as a crash.
 *
 * work SECONDS: says how many rounds each kind of work made, and exits with 1 if any answer was wrong. SIGTERM has it end
 * sooner.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define SIZE 65536

static atomic_int stop, wrong;

static void bad(const char *kind, const char *what)
{
	if (atomic_load(&stop))
		return;
	fprintf(stderr, "WRONG %s: %s (%s)\n", kind, what, strerror(errno));
	atomic_fetch_add(&wrong, 1);
}

#define CHECK(kind, good) do { if (!(good)) { bad(kind, #good); return 0; } } while (0)

static void fill(unsigned char *at, size_t size, unsigned seed)
{
	for (size_t i = 0; i < size; i++)
		at[i] = (seed = seed * 1103515245 + 12345) >> 16;
}

static int same(const unsigned char *at, size_t size, unsigned seed)
{
	for (size_t i = 0; i < size; i++)
		if (at[i] != (unsigned char)((seed = seed * 1103515245 + 12345) >> 16))
			return 0;
	return 1;
}

static int take(int fd, unsigned char *into, size_t size)
{
	for (size_t got = 0; got < size;) {
		ssize_t now = read(fd, into + got, size - got);
		if (now <= 0)
			return 0;
		got += now;
	}
	return 1;
}

static int give(int fd, const unsigned char *from, size_t size)
{
	for (size_t put = 0; put < size;) {
		ssize_t now = write(fd, from + put, size - put);
		if (now <= 0)
			return 0;
		put += now;
	}
	return 1;
}

/* Sends from one end and takes from the other, a piece at a time so that neither end waits for ever. */
static int through(int in, int out, unsigned seed)
{
	unsigned char sent[4096], got[4096];

	for (int i = 0; i < 16; i++) {
		fill(sent, sizeof(sent), seed + i);
		if (!give(in, sent, sizeof(sent)) || !take(out, got, sizeof(got)) || !same(got, sizeof(got), seed + i))
			return 0;
	}
	return 1;
}

static int processes(unsigned seed)
{
	int status;
	pid_t pid = fork();

	CHECK("process", pid >= 0);
	if (!pid) {
		if (seed & 1)
			_exit(seed & 63);
		execl("/proc/self/exe", "work", "exit", (char *)0);
		_exit(99);
	}
	CHECK("process", waitpid(pid, &status, 0) == pid && WIFEXITED(status));
	CHECK("process", WEXITSTATUS(status) == ((seed & 1) ? (int)(seed & 63) : 7));
	return 1;
}

static int pipes(unsigned seed)
{
	int ends[2];

	CHECK("pipe", !pipe2(ends, O_CLOEXEC));
	CHECK("pipe", through(ends[1], ends[0], seed));
	close(ends[0]);
	close(ends[1]);
	return 1;
}

/* Sleeps where fixes of pipe.patch and vfork.patch go: in a read, which can be woken and has to go on as if it had not
 * been, and in a vfork, which cannot. */
static int asleep(unsigned seed)
{
	struct timespec moment = { .tv_nsec = 1000000 * (1 + seed % 20) };
	int ends[2], status;
	char got = 0;
	pid_t pid;

	if (seed & 1) {
		pid = vfork();
		if (!pid) {
			syscall(SYS_nanosleep, &moment, 0);
			_exit(9);
		}
		CHECK("asleep", pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 9);
		return 1;
	}
	CHECK("asleep", !pipe2(ends, O_CLOEXEC) && (pid = fork()) >= 0);
	if (!pid) {
		nanosleep(&moment, 0);
		_exit(write(ends[1], "z", 1) != 1);
	}
	CHECK("asleep", read(ends[0], &got, 1) == 1 && got == 'z');
	CHECK("asleep", waitpid(pid, &status, 0) == pid && !status);
	close(ends[0]);
	close(ends[1]);
	return 1;
}

static int files_in(const char *kind, const char *place, unsigned seed)
{
	static _Thread_local unsigned char sent[SIZE], got[SIZE];
	char name[96], other[100];
	struct stat stat;
	int fd, back[2];

	snprintf(name, sizeof(name), "%s/work-%d-%u", place, gettid(), seed % 7);
	snprintf(other, sizeof(other), "%s.b", name);
	fill(sent, SIZE, seed);
	CHECK(kind, (fd = open(name, O_CREAT | O_TRUNC | O_RDWR | O_CLOEXEC, 0600)) >= 0);
	CHECK(kind, give(fd, sent, SIZE));
	CHECK(kind, seed % 16 || !fsync(fd));
	CHECK(kind, pread(fd, got, SIZE, 0) == SIZE && same(got, SIZE, seed));
	unsigned char *seen = mmap(0, SIZE, PROT_READ, MAP_SHARED, fd, 0);
	CHECK(kind, seen != MAP_FAILED && same(seen, SIZE, seed));
	munmap(seen, SIZE);
	CHECK(kind, !rename(name, other) && !fstat(fd, &stat) && stat.st_size == SIZE);
	CHECK(kind, !ftruncate(fd, 100) && !stat64(other, (struct stat64 *)&stat) && stat.st_size == 100);
	CHECK(kind, !pipe2(back, O_CLOEXEC));
	off_t from = 0;
	CHECK(kind, sendfile(back[1], fd, &from, 100) == 100 && take(back[0], got, 100) && same(got, 100, seed));
	close(back[0]);
	close(back[1]);
	close(fd);
	CHECK(kind, !unlink(other) && access(other, F_OK) && errno == ENOENT);
	return 1;
}

static int disk(unsigned seed)
{
	return files_in("disk", "/var", seed);
}

static int tmpfs(unsigned seed)
{
	return files_in("tmpfs", "/dev/shm", seed);
}

static int memory(unsigned seed)
{
	size_t size = (1 + seed % 32) * SIZE;
	unsigned char *at = mmap(0, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

	CHECK("memory", at != MAP_FAILED);
	for (size_t i = 0; i < size; i += 4096)
		at[i] = i / 4096 + seed;
	at = mremap(at, size, size * 2, MREMAP_MAYMOVE);
	CHECK("memory", at != MAP_FAILED);
	for (size_t i = 0; i < size; i += 4096)
		CHECK("memory", at[i] == (unsigned char)(i / 4096 + seed) && !at[size + i]);
	CHECK("memory", !mprotect(at, 4096, PROT_READ) && !madvise(at + size, size, MADV_DONTNEED) && !at[size]);
	CHECK("memory", !munmap(at, size * 2));
	return 1;
}

static int sockets(const char *kind, int family, unsigned seed)
{
	struct sockaddr_storage name = { .ss_family = family };
	socklen_t size = family == AF_INET ? sizeof(struct sockaddr_in) : sizeof(struct sockaddr_in6);
	int one = 1, all, here, there;

	if (family == AF_INET)
		((struct sockaddr_in *)&name)->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
	else
		((struct sockaddr_in6 *)&name)->sin6_addr = in6addr_loopback;
	all = socket(family, SOCK_STREAM | SOCK_CLOEXEC, 0);
	if (all < 0 && errno == EAFNOSUPPORT)
		return usleep(1000), 1;
	if (bind(all, (void *)&name, size)) {
		close(all);
		return errno == EADDRNOTAVAIL ? (usleep(1000), 1) : (bad(kind, "bind"), 0);
	}
	CHECK(kind, !listen(all, 4) && !getsockname(all, (void *)&name, &size));
	CHECK(kind, (here = socket(family, SOCK_STREAM | SOCK_CLOEXEC, 0)) >= 0);
	CHECK(kind, !setsockopt(here, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)));
	CHECK(kind, !connect(here, (void *)&name, size));
	CHECK(kind, (there = accept4(all, 0, 0, SOCK_CLOEXEC)) >= 0);
	CHECK(kind, through(here, there, seed) && through(there, here, seed + 1));
	/* No socket is left to wait out its time, or the ports would run out. */
	struct linger now = { 1, 0 };
	setsockopt(here, SOL_SOCKET, SO_LINGER, &now, sizeof(now));
	close(here);
	close(there);
	close(all);
	return 1;
}

static int tcp(unsigned seed)
{
	return sockets("tcp", AF_INET, seed);
}

static int tcp6(unsigned seed)
{
	return sockets("tcp6", AF_INET6, seed);
}

static int udp(unsigned seed)
{
	struct sockaddr_in name = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	socklen_t size = sizeof(name);
	unsigned char sent[1400], got[1500];
	int here = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0), there = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);

	CHECK("udp", here >= 0 && there >= 0 && !bind(there, (void *)&name, size) && !getsockname(there, (void *)&name, &size));
	for (int i = 0; i < 32; i++) {
		struct pollfd ready = { .fd = there, .events = POLLIN };
		fill(sent, sizeof(sent), seed + i);
		CHECK("udp", sendto(here, sent, sizeof(sent), 0, (void *)&name, size) == sizeof(sent));
		CHECK("udp", poll(&ready, 1, 5000) == 1 && recv(there, got, sizeof(got), 0) == sizeof(sent) && same(got, sizeof(sent), seed + i));
	}
	close(here);
	close(there);
	return 1;
}

static int local(unsigned seed)
{
	int ends[2];
	char room[CMSG_SPACE(sizeof(int))] = {0}, byte = 'x';
	struct iovec piece = { &byte, 1 };
	struct msghdr message = { .msg_iov = &piece, .msg_iovlen = 1, .msg_control = room, .msg_controllen = sizeof(room) };
	struct cmsghdr *about = CMSG_FIRSTHDR(&message);
	struct stat one, other;
	int passed;

	CHECK("unix", !socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, ends));
	CHECK("unix", through(ends[0], ends[1], seed));
	about->cmsg_level = SOL_SOCKET;
	about->cmsg_type = SCM_RIGHTS;
	about->cmsg_len = CMSG_LEN(sizeof(int));
	memcpy(CMSG_DATA(about), &ends[0], sizeof(int));
	CHECK("unix", sendmsg(ends[0], &message, 0) == 1 && recvmsg(ends[1], &message, MSG_CMSG_CLOEXEC) == 1);
	memcpy(&passed, CMSG_DATA(CMSG_FIRSTHDR(&message)), sizeof(int));
	CHECK("unix", !fstat(ends[0], &one) && !fstat(passed, &other) && one.st_ino == other.st_ino);
	close(passed);
	close(ends[0]);
	close(ends[1]);
	return 1;
}

static int waits(unsigned seed)
{
	struct itimerspec soon = { .it_value.tv_nsec = 200000 + seed % 1000 * 1000 };
	int all = epoll_create1(EPOLL_CLOEXEC), timer = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC), event = eventfd(0, EFD_CLOEXEC);
	struct epoll_event says = { .events = EPOLLIN, .data.fd = timer };
	uint64_t count = 3;

	CHECK("wait", all >= 0 && timer >= 0 && event >= 0 && !epoll_ctl(all, EPOLL_CTL_ADD, timer, &says));
	says.data.fd = event;
	CHECK("wait", !epoll_ctl(all, EPOLL_CTL_ADD, event, &says) && !timerfd_settime(timer, 0, &soon, 0));
	CHECK("wait", epoll_wait(all, &says, 1, 5000) == 1 && says.data.fd == timer && read(timer, &count, 8) == 8 && count == 1);
	CHECK("wait", write(event, &count, 8) == 8 && epoll_wait(all, &says, 1, 5000) == 1 && says.data.fd == event);
	close(event);
	close(timer);
	close(all);
	return 1;
}

static int watched(unsigned seed)
{
	char name[64], room[512];
	int all = inotify_init1(IN_CLOEXEC | IN_NONBLOCK), fd;

	snprintf(name, sizeof(name), "/dev/shm/seen-%d-%u", gettid(), seed % 5);
	CHECK("inotify", all >= 0 && mkdir(name, 0700) == 0 && inotify_add_watch(all, name, IN_CREATE | IN_DELETE) >= 0);
	strcat(name, "/x");
	CHECK("inotify", (fd = open(name, O_CREAT | O_CLOEXEC, 0600)) >= 0 && !close(fd) && !unlink(name));
	struct inotify_event *event = (void *)room;
	CHECK("inotify", read(all, room, sizeof(room)) > 0 && event->mask & IN_CREATE && !strcmp(event->name, "x"));
	*strrchr(name, '/') = 0;
	CHECK("inotify", !rmdir(name));
	close(all);
	return 1;
}

static int keys(unsigned seed)
{
	char name[48], secret[32], got[64];

	snprintf(name, sizeof(name), "work-%d-%u", gettid(), seed % 11);
	fill((void *)secret, sizeof(secret), seed);
	long key = syscall(SYS_add_key, "user", name, secret, sizeof(secret), -2 /* the process's own ring */);
	if (key < 0 && (errno == ENOSYS || errno == EDQUOT || errno == EPERM))
		return usleep(1000), 1;
	CHECK("key", key > 0);
	CHECK("key", syscall(SYS_keyctl, 11 /* read */, key, got, sizeof(got)) == sizeof(secret) && !memcmp(got, secret, sizeof(secret)));
	CHECK("key", !syscall(SYS_keyctl, 9 /* unlink */, key, -2));
	return 1;
}

static int looks(unsigned seed)
{
	static const char *const files[] = { "/proc/self/maps", "/proc/meminfo", "/proc/net/tcp", "/proc/stat", "/proc/self/smaps_rollup",
					     "/proc/vmstat", "/proc/net/netlink", "/proc/mounts", "/proc/interrupts", "/proc/buddyinfo" };
	char room[4096];
	ssize_t all = 0, now;
	int fd = open(files[seed % 10], O_RDONLY | O_CLOEXEC);

	if (fd < 0)
		return errno == ENOENT ? 1 : (bad("proc", files[seed % 10]), 0);
	while ((now = read(fd, room, sizeof(room))) > 0)
		all += now;
	CHECK("proc", !now && all > 0);
	close(fd);
	return 1;
}

static const struct kind {
	const char *name;
	int (*work)(unsigned seed);
} kinds[] = {
	{ "process", processes }, { "pipe", pipes }, { "disk", disk },	   { "tmpfs", tmpfs },	   { "memory", memory },
	{ "tcp", tcp },		  { "tcp6", tcp6 },  { "udp", udp },	   { "unix", local },	   { "wait", waits },
	{ "inotify", watched },	  { "key", keys },   { "proc", looks },	   { "asleep", asleep },
};
#define KINDS (sizeof(kinds) / sizeof(*kinds))

static atomic_long rounds[KINDS];

static void *worker(void *which)
{
	unsigned seed = (unsigned long)which * 7919 + 1;
	size_t kind = (size_t)which % KINDS;

	while (!atomic_load(&stop) && kinds[kind].work(seed++))
		atomic_fetch_add(&rounds[kind], 1);
	return 0;
}

static void wake(int signal)
{
	(void)signal;
}

int main(int argc, char **argv)
{
	pthread_t threads[2 * KINDS];

	if (argc > 1 && !strcmp(argv[1], "exit"))
		return 7;
	signal(SIGTERM, wake);
	for (size_t i = 0; i < 2 * KINDS; i++)
		pthread_create(&threads[i], 0, worker, (void *)i);
	sleep(argc > 1 ? atoi(argv[1]) : 5);
	atomic_store(&stop, 1);
	for (size_t i = 0; i < 2 * KINDS; i++)
		pthread_join(threads[i], 0);
	for (size_t i = 0; i < KINDS; i++)
		printf("%s %ld%s", kinds[i].name, atomic_load(&rounds[i]), i + 1 < KINDS ? ", " : "\n");
	printf("%d wrong\n", atomic_load(&wrong));
	return atomic_load(&wrong) != 0;
}
