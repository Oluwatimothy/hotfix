// SPDX-License-Identifier: Apache-2.0
/* freeze SECONDS: goes to the background, and lets nobody write to the root file system until the time is over. */
#define _DEFAULT_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define FREEZE _IOWR('X', 119, int)
#define THAW _IOWR('X', 120, int)

int main(int argc, char **argv)
{
	int root = open("/", O_RDONLY);

	if (argc != 2 || root < 0 || ioctl(root, FREEZE, 0)) {
		perror("freeze");
		return 2;
	}
	/* Whoever started this may go on, and knows that it is so. */
	if (!daemon(1, 0))
		sleep(atoi(argv[1]));
	return ioctl(root, THAW, 0) ? 2 : 0;
}
