<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/pictures/hotfix-dark.png">
    <img alt="Hotfix. Fixes the kernel of every machine in a virtax cluster, while they run." src="docs/pictures/hotfix-light.png">
  </picture>
</h1>

Every dash up there is a function of the kernel that [virtax](https://github.com/boxd-sh/virtax) gives its machines, 73,307
of them. The orange ones are the 865 that Hotfix replaced under a Postgres that was answering 14,000 queries a second. Its
processors stood still for 1.3 ms, and not one connection dropped.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/pictures/roll-dark.gif">
  <img alt="hotfix roll fixes/: a rehearsal on a copy, then six machines with 232 fixes in force, one after the other, while Postgres goes on answering." src="docs/pictures/roll-light.gif">
</picture>

**[Watch the film, 2:15](https://youtu.be/hEu9lqHqe8k)** · [Run it](#run-it) · [How it works](docs/design.md) · [What was measured](docs/measured.md)

## Why

A kernel bug is found, and the fix is out. To get it, every machine has to restart: connections drop, caches go cold, and
whatever was in memory is gone. Machines that sleep are worse off. The old kernel is part of their memory, so they wake up
with the bug, months later if need be. So does every machine that is made from an old point.

Hotfix takes the commit that fixes the bug and builds the new code for exactly the kernel that is running. It tries that on a
copy of one of your machines. Then it swaps the functions in memory, a few machines at a time. For one fix, a machine
typically stands still for less than a tenth of a millisecond.

A fix is made from a commit, with one command:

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
```

## The commands

```sh
hotfix forge keyctl 5e6bf97cb -o fixes/   # a commit becomes a fix, or you hear why it can't
hotfix show fixes/keyctl-*.hotfix         # what it changes in the kernel
hotfix rehearse fixes/ --on MACHINE       # try it on a copy of a machine, and only there
hotfix roll fixes/                        # rehearse, then fix every machine, a few at a time
hotfix status fixes/                      # how every machine stands, as its kernel says now
hotfix bake fixes/                        # fix the points that new machines are made from
hotfix serve fixes/                       # keep the cluster that way, and show it on a page
```

`fixes/` is a directory, and what is in it is what is in force. To undo a fix, take its file out and roll again.

## What is new here

- **Live patching for a kernel that has no support for it.** Linux's own livepatch needs a function tracer, and virtax's
  guest kernel is built without one. Hotfix has an engine of its own, in one kernel module of about a thousand lines.
- **From an upstream commit to a signed fix, with nothing done by hand.** 764 of the commits between Linux 6.18.66 and
  6.18.71 change code in virtax's kernel. Hotfix makes a fix of 612 of them, and says of each of the others why not.
- **A rehearsal on the real thing.** Not on a test system that looks like production, but on a copy of a production machine
  as it was a second ago, memory and all. virtax makes that cheap enough to do every time.
- **The whole fleet, awake or not.** Running machines, sleeping machines, stopped machines, points, and whatever is created
  next.
- **A directory is all there is to it.** The fixes in it are what is to be in force. `hotfix serve` keeps the cluster that
  way.

## Under the hood

```
tcp_sendmsg_locked, in the memory of a running machine

  before   f3 0f 1e fa   41 57 41 56 49   89 f6 ...    the old function: 4,291 bytes
  after    f3 0f 1e fa   e9 67 24 9a 18   89 f6 ...    jump to the new one: 4,337 bytes
```

1. **Forge.** Each file that the commit goes into is compiled twice, with it and without it, just as virtax builds its
   kernel. The functions that came out different are the fix. Every other difference has to be accounted for, or there is no
   fix.
2. **Rehearse.** virtax captures a machine with its memory. The copy runs on a network that nothing leaves, takes the fix,
   gives it up and takes it again. If it warns, hangs or crashes, that is where the rollout ends.
3. **Swap.** The stacks of all tasks are walked while the machine runs on, to be sure that nobody is inside an old function.
   Then all processors stop, five bytes at each function become a jump, and they go on. It is all of the fixes in that
   instant, or none.
4. **Waves.** One machine, then 4, 16, 64. After each wave every machine that was told so far is asked how it does. One that
   is hurt ends it for all.
5. **Sleepers and points.** A machine that sleeps gets the fix as it wakes, before virtax shows it as running. An old point
   is made anew, with the fix in its memory.

A machine that restarts puts its fixes in by itself. Take a file out of the directory, and that fix is undone everywhere.

## What was measured

All on one host with 4 processors and 16 GB, which ran the whole of virtax 0.1.21 with its own guest kernel.

A Postgres that 8 clients keep busy, five rounds of each:

| | nothing done | **all 232 fixes put in** | a restart |
|---|---:|---:|---:|
| connections that broke | 0 of 8 | **0 of 8** | 8 of 8 |
| a session with a temporary table | kept | **kept** | lost |
| the slowest answer | 28 ms | **28 ms** | |
| longest without a new connection | 100 ms | **120 ms** | 3,350 ms |

How long a machine stands still, measured on 6 machines over and over:

| | median | most |
|---|---:|---:|
| one fix | **0.07 ms** | 4.1 ms |
| all 232 at once, 865 functions | **1.0 ms** | 2.5 ms |
| all 232 at once, on a host kept busy by the database | **1.8 ms** | 15.5 ms |

It is not free. Getting 232 fixes ready takes processor time, and in those 20 seconds the database gave 19 % fewer answers.
[What was measured](docs/measured.md) has the rest, what the numbers do not say, and how to get them again.

## Run it

You need a virtax cluster (one host with `virtax-install up` will do), the API key for it, and a Linux machine with
docker, git, musl-gcc, Rust, the target `x86_64-unknown-linux-musl`, and what a kernel is built with.

```sh
# the command, and the key that your fixes are signed with
cargo install --path crates/cli
hotfix key

# builds the agent, and prints a block for your cluster.toml
setup/agent registry.example/hotfix-agent:1

# with that block in it
virtax-install up cluster.toml

# builds the kernel of your virtax once more, and gets Linux's history
setup/kernel 0.1.21 ~/hotfix-kernel
. ~/hotfix-kernel/env
```

Then make a fix, look at it, and have the cluster take it:

```sh
# a small test that tells a kernel with the fix from one without it
musl-gcc -Os -static -s -o probes/keyctl probes/keyctl.c

# a commit of the stable branch, or files with patches
mkdir fixes
hotfix forge keyctl 5e6bf97cb --probe probes/keyctl -o fixes/
hotfix show fixes/keyctl-*.hotfix

# how every machine stands; this changes nothing
hotfix status fixes/

# rehearse, then roll out in waves
hotfix roll fixes/
```

`hotfix` rolls out to every machine that your API key can see. `tests/cluster/live.sh` tries all of this on a cluster with
nothing else on it, with fixes that are right and fixes that are wrong, and asks the kernels themselves what is in force.

To undo it, take the file away and roll again. `hotfix bake fixes/` makes new points of the old ones. `hotfix serve fixes/`
keeps the cluster that way from then on, and shows on http://127.0.0.1:7475 how it stands. The bar is the kernel's code, from
its first byte to its last, and the orange in it is what has been replaced:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/pictures/page-dark.png">
  <img alt="The page of hotfix serve: all 6 machines are fixed, and where in the kernel 232 fixes are." src="docs/pictures/page-light.png">
</picture>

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

| directory | |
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
