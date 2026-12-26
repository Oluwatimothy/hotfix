# Hotfix

Fixes the kernel of every machine in a [virtax](https://github.com/boxd-sh/virtax) cluster while the machines run.

A kernel bug is found, and a fix is out. Today that means restarting every machine: connections drop, caches go cold,
and whatever was in memory is lost. Machines that sleep have the old kernel in their memory, so they wake up with the
bug, months later if need be. So does every machine made from an old point.

Hotfix takes the commit that fixes the bug, makes machine code out of it for exactly the kernel that runs, and swaps the
functions in memory. The machines stand still for @@STILL@@ and lose nothing.

```console
$ hotfix forge keyctl 5e6bf97cb --probe probes/keyctl -o fixes/
Linux 6.18.66, build 56a908eb5adcb0a3f680997d525562931722c5d0
keyctl  hf_1ac51c6ff4716d24  for Linux 6.18.66, build 56a908eb5adcb0a3f680997d525562931722c5d0
  c14c43797637  keys: keyctl_pkey: replace BUG with return -EOPNOTSUPP  (needed for it)
  7433ef248a77  KEYS: Protect pkey method checks against type removal  (needed for it)
  5e6bf97cbe0e  KEYS: Fix asym key overflow in keyctl_pkey_verify()
  security/keys/keyctl_pkey.c  keyctl_pkey_params_get_2 at 0xffffffff81827fe0, 347 bytes, now 501
  security/keys/keyctl_pkey.c  keyctl_pkey_query at 0xffffffff81828150, 253 bytes, now 308
  security/keys/keyctl_pkey.c  keyctl_pkey_e_d_s at 0xffffffff81828260, 378 bytes, now 410
  security/keys/keyctl_pkey.c  keyctl_pkey_verify at 0xffffffff818283f0, 283 bytes, now 285
  brings its own test
forged fixes/keyctl-56a908eb5adc.hotfix in 6.4 s

$ hotfix roll fixes/
rehearsal of 1 on a copy of mch_58ddb0c417a0b0988d2b, kernel 56a908eb5adc: went well  (1585 ms)
mch_b4f9cfb80a63ae945a8e  postgres             1 in force, stood still for 74 us  (48 ms)
mch_1cfd96ddc1b1fc9ac95b  client               1 in force, stood still for 101 us  (29 ms)
mch_99d1ee19cf74b49c29a3  jobs                 1 in force, stood still for 123 us  (36 ms)
mch_8ee2619c23daea9957d7  api                  1 in force, stood still for 316 us  (51 ms)
mch_007903e17278f23143f4  web                  1 in force, stood still for 64 us  (33 ms)
mch_58ddb0c417a0b0988d2b  sleeper              hibernated, and will be as wanted once it wakes  (12 ms)
5 as wanted, 1 ready for when they wake
```

## What is new here

- **Live patching for a kernel that has no support for it.** virtax's guest kernel is built without the function tracer
  that livepatch needs. Hotfix has an engine of its own, in one kernel module of about a thousand lines.
- **From an upstream commit to a signed fix, with nothing done by hand.** Of the 764 commits between Linux 6.18.66 and
  6.18.71 that change code in virtax's kernel, it makes a fix of 612. Every one of the others is refused,
  with the reason.
- **It rehearses on a copy of the real thing.** Before any machine is touched, one is captured with its memory, and the
  copy goes through it all on a network that nothing leaves. Only virtax makes that cheap enough to do every time.
- **Machines that sleep are not forgotten.** They get the fix as they wake, before virtax shows them as running. Points
  can be baked anew with the fix in their memory.
- **It is declarative.** A directory of fixes says what is to be in force. `hotfix serve` keeps the whole cluster that
  way, whatever comes, wakes or starts again.

[How it works](docs/design.md) goes through each part. [What was measured](docs/measured.md) says how each number here
came about, and how to get it again.

## What was measured

On one host with 4 processors and 16 GB, running all of virtax 0.1.21 and its own guest kernel.

@@TABLE@@

## Run it

You need a virtax cluster (one host with `virtax-install up` will do), the API key for it, and a Linux machine with
docker, git, musl-gcc, Rust, the target `x86_64-unknown-linux-musl`, and what a kernel is built with.

```sh
cargo install --path crates/cli                      # the command, hotfix
hotfix key                                           # the key that your fixes are signed with

setup/agent registry.example/hotfix-agent:1          # builds the agent, and prints a block for your cluster.toml
virtax-install up cluster.toml                       # with that block in it

setup/kernel 0.1.21 ~/hotfix-kernel                  # the kernel of your virtax, once more, and Linux's history
. ~/hotfix-kernel/env
```

Then make a fix, look at it, and have the cluster take it:

```sh
mkdir fixes
musl-gcc -Os -static -s -o probes/keyctl probes/keyctl.c    # tells a kernel that has the fix from one that needs it
hotfix forge keyctl 5e6bf97cb --probe probes/keyctl -o fixes/    # a commit of the stable branch, or files with patches
hotfix show fixes/keyctl-*.hotfix
hotfix status fixes/                                 # how every machine stands; changes nothing
hotfix roll fixes/                                   # rehearse, then roll out in waves
```

`hotfix` rolls out to every machine that your API key can see. `tests/cluster/live.sh` tries all of this on a cluster with
nothing else on it, with fixes that are right and fixes that are wrong, and asks the kernels themselves what is in force.

To undo it, take the file away and roll again. `hotfix serve fixes/` keeps the cluster that way from then on and shows it
on http://127.0.0.1:7475. `hotfix bake fixes/` makes new points of the old ones.

Fixes need no change to the machines' images. The machines need no network.

## What it does not do

- **x86-64 only.** virtax runs on arm64 too; the engine and the forge do not yet.
- **Not every change can be made to a running kernel.** What changes the layout of a type, or data in use, is refused.
  For those a machine still has to start again.
- **It trusts the person who forges.** The forge shows that a fix replaces the right code and fits the kernel. That the
  change itself is a good one, it cannot show. The rehearsal catches what warns, hangs or crashes on a copy of your own
  machine within the time it runs there, and no more.
- **The engine and the fixes stay in memory** until the machine starts again, even those that were taken back. That is
  some 60 KB for each.
- **On a crowded host a machine can stand still for longer.** All its processors have to be stopped at the same time,
  and one that the host does not run just then is waited for.
- **It is young.** It has been tested on one cluster, on two kernels of virtax, by the person who wrote it.

## What is where

| | |
|---|---|
| [`engine/`](engine) | the kernel module that swaps functions |
| [`crates/forge`](crates/forge) | makes fixes out of commits |
| [`crates/fix`](crates/fix) | the format of a fix, and its signature |
| [`crates/agent`](crates/agent) | the guest service in each machine |
| [`crates/fleet`](crates/fleet) | rollouts, rehearsals, copies, points, and the keeper |
| [`crates/cli`](crates/cli) | the command, and the page |
| [`probes/`](probes) | tests that a fix can bring along |
| [`setup/`](setup), [`tests/`](tests) | getting started, and what loads a guest while its kernel is changed |

The engine is under the GPL 2.0, as is the code of each fix, which is Linux's. All the rest is under the Apache License
2.0. `crates/agent/proto/virtax` is virtax's.
