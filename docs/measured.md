# What was measured

Everything here ran on one host: a virtual machine with 4 processors (AMD EPYC) and 16 GB, on which one virtax 0.1.21
runs whole, with its control plane, its storage, its ingress and its worker. The machines on it had 2 processors and 512
MB each, and virtax's own kernel, Linux 6.18.66. That host is small and shared by all of this, which makes most numbers
here worse than they would be on a real one. None of them says anything about hosts with many processors or clusters with
many hosts.

"All the fixes" below are the @@SET@@ that come out of [the sweep](#how-much-of-linux-can-be-given-to-a-kernel-that-runs)
when those that change the same file are made into one: @@SETCOMMITS@@ commits of Linux, @@SETFUNCTIONS@@ functions.

## How long a machine stands still

From before the processors are told to stop until after the last of them has gone on, as the engine measures it. 6
machines, put in and taken out over and over.

@@STILLTABLE@@

**Most stops are short and some are not.** About one in ten takes 1 to 8 ms. To find out where that goes, a build of the
engine noted the time at each step, and how long the host had kept each processor waiting (KVM tells a guest that). Of 50
stops, each of the 11 that took over 1 ms had lost 1.7 to 3.2 ms on at least one processor that way. Of the 39 others, 31
had lost nothing. All of virtax wakes up on the same 4 processors when a rollout writes to the cluster's state, and the
first machine is changed right then. So this is what a crowded host costs, and a worker that is not also the control plane
should see less of it. That last part was not tested.

## What a database notices

[`tests/cluster/against-a-restart.sh`](../tests/cluster/against-a-restart.sh): a client asks a Postgres for 20 seconds,
over 8 connections that stay open and over one new connection after another. Three seconds in, all the fixes go into the
database's kernel and the client's, or out of them, or the database's machine is restarted. 5 rounds.

@@PGTABLE@@

With the fixes on their way in there are 16 % fewer answers. The host is busy with the rehearsal then: a copy of a
machine runs beside it on the same 4 processors.

## How much of Linux can be given to a kernel that runs

[`crates/forge/examples/sweep.rs`](../crates/forge/examples/sweep.rs) takes every commit between Linux 6.18.66 and
6.18.71, one by one, and makes a fix of it if that can be done.

| | commits |
|---|---:|
| between the two versions | 2,624 |
| change nothing that is in virtax's kernel | 1,860 |
| **change code in it** | **764** |
| **made into a fix** | **612 (80 %)** |
| refused: changes the layout of a type | 72 |
| refused: only runs at boot | 29 |
| refused: changes data that is in use | 28 |
| refused: no room for the jump, for the kernel rewrites that place itself | 8 |
| refused: does not apply, not even with the earlier changes to the same files | 5 |
| refused: something is gone, or moved to another file, that running code may still refer to | 5 |
| refused: not only C | 3 |
| refused: does not compile, for it removes what only an earlier change to another file stopped using | 1 |
| refused: is in use the whole time | 1 |

Half of the fixes took less than 7 seconds each and nine in ten less than 35, eight at a time on 8 processors. The longest
took 12 minutes, as it needs 8 earlier commits, and the forge finds out which by trying.

"Made into a fix" means that the forge accounted for every difference between the two kernels. It does not mean that each
fix was tried by what it repairs: nobody has a test for each of them. What was done with all of them is in the next part.

## Whether it holds

@@HOLDS@@

## Machines that sleep

@@SLEEP@@

## What this found in Hotfix itself

Measuring was worth it for these alone, and so was having the code read against its own promises. All are repaired.

- **`hotfix serve` had a way around its own waves.** With 36 machines, one more fix had them stand still for 48 ms (the
  median) where `hotfix roll` took under one. The keeper looks at each machine that was changed within the last minute
  every two seconds, and that look brought it to whatever was wanted by then: all of them at the same moment, before the
  first wave had been watched. The long stops were the lesser harm. A fix that crashes a kernel only later would have
  reached every machine under watch instead of one. Such a look changes nothing now until a rollout has ended well, all
  that changes machines takes turns with the rest, and `live.sh` has a part for it that failed before. The same change
  has a median of 0.15 ms now, and 4.3 ms at most.
- **A line in the log stopped a database for a tenth of a second.** The agent named all 243 fixes in one line. That went
  out through the serial port, where the kernel does not let go of the processor before the last character is out.
  Changing 733 functions took 1 ms, saying so took 110.
- **A machine that had just been captured stood still for 47 ms with all the fixes.** Its memory was write-protected, so
  each page that the engine wrote to waited for the host. The engine now has the pages before it stops anything.
- **A kernel that crashed in a rehearsal was noticed after 31 seconds,** because the thread it took down was the agent's,
  with its lock held. It takes 1.8 now. For harm that comes later, it went from 29 seconds to 0.7.
- **The waves did not keep all that they promised.** No run on the cluster had shown any of this; reading the code did.
  Machines with different kernels went in the same waves, so 85 with one kernel could have opened the way for 200 with
  another at once. A machine that was told but could not be changed counted as if it had gone well. One that was hurt
  after its own wave had been watched was not looked at again. The order for a stopped machine could lack the fixes for
  its kernel, and be called complete. And one new kernel that no copy could be had of kept `hotfix serve` from changing
  anything at all.
- **So the fleet is now tested against a cluster that is made up,** at virtax's own API, with kernels that crash, hang or
  warn when they are told to: 46 tests in 20 to 30 seconds, for what no real cluster does on demand.
- **A second reading, from scratch, found eleven more.** A machine that its owner stopped was taken for
  one that the fix had brought down, which ended the rollout. One that was woken with its order and then hung was not. An
  order that had been withdrawn was still counted as ready.
- **Then the repaired rules were broken on purpose, one at a time:** 37 of them. Six of those went unnoticed at
  first, and the tests were made better until none did.
- **The console hung the agent.** In the middle of a measurement three agents stopped answering. Their machines' serial
  ports had stopped sending, and they were waiting to write a line. [What was found out about that](design.md#where-virtax-got-in-the-way).
- **An undo that had failed once was refused from then on,** and kept the undo from the other machines as well. That
  showed when the three machines above were put right.
- **A fix that was taken back and then rolled out again did not outlive a restart.** The agent had taken the file off the
  disk, still had the fix in its memory, and said that it need not be sent again. `live.sh` found that one on the day it
  was written.
- **Two names for one function.** The compiler folds functions that are the same into one. Only the first name was
  compared, so a change to the second one alone could have been missed. A test with real compiled code found it.

## What was not measured

- More than one host, more than 4 processors on it, more than 36 machines at a time.
- How a machine does with the fixes in it for weeks. The longest was @@LONGEST@@.
- arm64, which the engine does not support.
- Any kernel but two that virtax has shipped.
