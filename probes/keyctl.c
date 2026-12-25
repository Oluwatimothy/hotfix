// SPDX-License-Identifier: Apache-2.0
/*
 * Whether keyctl_pkey_verify() reads past the end of a signature (Linux 94cd21592349, "KEYS: Fix asym key overflow in
 * keyctl_pkey_verify()"). It is shown a signature that is one byte short, with the missing byte right behind it. A
 * kernel that keeps to the length it is given refuses it; one that reads on finds a good signature.
 *
 * Exits with 0 on a kernel that has the fix, 1 on one that needs it, and 2 where that cannot be told. It reads nothing
 * but its own memory on either, and its key is gone with it.
 *
 *	musl-gcc -Os -static -s -o keyctl keyctl.c
 */
#include <errno.h>
#include <linux/keyctl.h>
#include <sys/syscall.h>
#include <unistd.h>

#include "keyctl.h"

static int verifies(int key, unsigned int length)
{
	struct keyctl_pkey_params about = { .key_id = key, .in_len = sizeof(digest), .in2_len = length };

	return !syscall(SYS_keyctl, KEYCTL_PKEY_VERIFY, &about, "enc=pkcs1 hash=sha256", digest, signature);
}

int main(void)
{
	int key = syscall(SYS_add_key, "asymmetric", "", certificate, sizeof(certificate), KEY_SPEC_PROCESS_KEYRING);

	if (key < 0 || !verifies(key, sizeof(signature)))
		return 2;
	return verifies(key, sizeof(signature) - 1);
}
