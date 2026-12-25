# Hotfix

Fixes the kernel of every machine in a [virtax](https://github.com/boxd-sh/virtax) cluster while the machines run.

A kernel bug is found, and a fix is out. Today that means restarting every machine: connections drop, caches go cold,
and whatever was in memory is lost. Machines that sleep have the old kernel in their memory, so they wake up with the
bug, months later if need be. So does every machine made from an old point.

Hotfix takes the commit that fixes the bug, makes machine code out of it for exactly the kernel that runs, and swaps the
functions in memory. The machines stand still for @@STILL@@ and lose nothing.

```console
$ hotfix forge keyctl 5e6bf97cb --probe probes/keyctl -o fixes/
keyctl  hf_5e308126045ebe28  for Linux 6.18.66, build 56a908eb5adc…
  c14c43797637  keys: keyctl_pkey: replace BUG with return -EOPNOTSUPP  (needed for it)
  7433ef248a77  KEYS: Protect pkey method checks against type removal  (needed for it)
  5e6bf97cbe0e  KEYS: Fix asym key overflow in keyctl_pkey_verify()
  brings its own test

$ hotfix roll fixes/
@@ROLL@@
```

## What is new here

- **Live patching for a kernel that has no support for it.** virtax's guest kernel is built without the function tracer
  that livepatch needs. Hotfix has an engine of its own, in one kernel module of some 840 lines.
- **From an upstream commit to a signed fix, with nothing done by hand.** Of the @@IN@@ commits between Linux 6.18.66 and
  6.18.71 that change code in virtax's kernel, it makes a working fix of @@FORGED@@. Every one of the others is refused,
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

On one host with 4 processors and 16 GB, running virtax 0.1.21 and its own guest kernel.

@@TABLE@@

## Run it

You need a virtax cluster (one host with `virtax-install up` will do), the API key for it, and a Linux machine with
docker, git, Rust, the target `x86_64-unknown-linux-musl`, and what a kernel is built with.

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
hotfix forge keyctl 5e6bf97cb -o fixes/              # a commit of the stable branch, or files with patches
hotfix show fixes/keyctl-*.hotfix
hotfix status fixes/                                 # how every machine stands; changes nothing
hotfix roll fixes/                                   # rehearse, then roll out in waves
```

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
