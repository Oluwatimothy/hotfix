# What was measured

Everything here ran on one host: a virtual machine with 4 processors (AMD EPYC) and 16 GB, on which one virtax 0.1.21
runs whole, with its control plane, its storage, its ingress and its worker. The machines on it had 2 processors and 512
MB each, and virtax's own kernel, Linux 6.18.66. That host is small and shared by all of this, which makes most numbers
here worse than they would be on a real one. None of them says anything about hosts with many processors or clusters with
many hosts.

"All the fixes" below are the 232 that come out of [the sweep](#how-much-of-linux-can-be-given-to-a-kernel-that-runs)
when those that change the same file are made into one: 625 commits of Linux, 865 functions.

## How long a machine stands still

From before the processors are told to stop until after the last of them has gone on, as the engine measures it. 6
machines, put in and taken out over and over: one fix (4 functions) 15 times, all of them 8 times.

| in microseconds | median | 90 % are under | most |
|---|---:|---:|---:|
| **one fix, put in** | **72** | 248 | 4,118 |
| the same on the machine that was just captured for the rehearsal | 358 | 1,133 | 1,221 |
| one fix, taken out | 92 | 2,915 | 6,289 |
| **all 232 fixes, put in** | **1,029** | 1,256 | 2,464 |
| the same on the machine that was just captured | 1,495 | 1,604 | 1,604 |
| all 232 fixes, taken out | 1,122 | 1,831 | 2,794 |

**Most stops are short and some are not.** With one fix, about one in ten takes 1 to 6 ms. To find out where that goes, a
build of the engine noted the time at each step, and how long the host had kept each processor waiting (KVM tells a guest
that). Of 50 stops, each of the 11 that took over 1 ms had lost 1.7 to 3.2 ms on at least one processor that way. Of the 39
others, 31 had lost nothing. All of virtax wakes up on the same 4 processors when a rollout writes to the cluster's state,
and the first machine is changed right then. So this is what a crowded host costs, and a worker that is not also the control
plane should see less of it. That last part was not tested.

The machines in the table had little to do. While the database of the next part was being asked by 8 clients, which takes
most of these 4 processors, all the fixes went into 6 machines three times over. Of those 18 stops the median was 1.8 ms and
the longest 15.5 ms. The database itself stood still for 1.1, 1.3 and 1.3 ms.

## What a database notices

[`tests/cluster/against-a-restart.sh`](../tests/cluster/against-a-restart.sh): a client asks a Postgres for 20 seconds,
over 8 connections that stay open and over one new connection after another. Three seconds in, all the fixes go into the
database's kernel and the client's, or out of them, or the database's machine is restarted. 5 rounds.

| median of 5 rounds, and the worst | nothing | all 232 fixes in | all out | a restart |
|---|---:|---:|---:|---:|
| connections that broke, of 8 | 0 | **0** | **0** | 8, every time |
| a session with a temporary table | kept | **kept** | **kept** | lost, every time |
| answers in 20 seconds | 198,918 | 161,499 | 200,910 | 29,902 |
| the slowest answer, ms | 25.6, worst 28.2 | **21.1, worst 28.1** | 17.9, worst 44.6 | |
| new connections that failed | 0 | **0** | **0** | 5 to 7 |
| longest without a new connection, ms | 80, worst 100 | **100, worst 120** | 40, worst 80 | 3,290, worst 3,350 |
| it took, in seconds | | 12.8 to 15.3 | 3.5 to 3.6 | 2.5 to 2.7 |

With the fixes on their way in there are 19 % fewer answers. The host is busy with the rehearsal then, for which a copy of a
machine runs on the same 4 processors, and each machine checks and links 232 fixes.

The fifth round was done twice. The first time the host's disk was full up to
[where virtax lets no guest write](design.md#what-it-costs-a-cluster): the fixes went in with the warning that a restart
would lose them, or were refused, as the file system's own thread was stuck in a function that they change. No connection
broke then either, but that is no measurement of a rollout.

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

**One kernel, as hard as could be.** [`tests/cluster/torture.sh`](../tests/cluster/torture.sh) has a machine take 234 fixes,
which are the 232 and two more that go where tasks are asleep. Each goes in and out by itself, then they go in one after the
other, and then for a minute all of them go out and in again in one instant each. Those were 1,101 changes, and every one was
made. All the while the kernel is kept busy with processes, pipes, files, memory, sockets, keys and more, and each of its
answers is checked. **None was wrong.** Both processors are also interrupted, all the time, in the one way that nothing in a
kernel can hold off. 38,289 of those interrupts came upon code that was only half written, and were sent on to where they
belonged. One more fix is for a function that a thread never leaves. It cannot be made, and was refused.

**The whole of it, on a cluster.** [`tests/cluster/live.sh`](../tests/cluster/live.sh) has 46 checks, and asks the kernels
themselves whether a fix is in force. Machines run, sleep, are stopped in their sleep, start anew, cannot write to their
disk, and are made from an old point. Fixes are good, crash the kernel, crash it only later, or have it warn. It takes three
minutes.

**With more machines.** `hotfix serve` looked after 6 machines, and 30 more were made from an old point within 7 seconds, 6
at a time. All 36 had every fix 3 seconds later. They had stood still for 0.95 ms (the median), and for up to 49 ms: this is
a host with 4 processors that starts 6 machines at a time. One more fix for all 36 took 8 seconds with its rehearsal and its
waves, and a median of 0.10 ms, 3.4 ms at most.

## Machines that sleep

From when a machine is told to wake until virtax shows it as running:

| | milliseconds |
|---|---:|
| without the agent, 8 times | 117 to 175, median 140 |
| with the agent, and nothing to do, 8 times | 266 to 334, median 316 |
| one fix was laid ready for it, 3 times | 418, 419, 462 |
| all 232 were laid ready for it, 3 times | 1,383, 1,400, 1,405 |

Right after each of those last six wakes the machine's kernel was asked, and every fix was in force.

## What this found in Hotfix itself

Measuring was worth it for these alone, and so was having the code read against its own promises. All are repaired.

- **`hotfix serve` had a way around its own waves.** With 36 machines, one more fix had them stand still for 48 ms (the
  median) where `hotfix roll` took under one. The keeper looks at each machine that was changed within the last minute
  every two seconds, and that look brought it to whatever was wanted by then: all of them at the same moment, before the
  first wave had been watched. The long stops were the lesser harm. A fix that crashes a kernel only later would have
  reached every machine under watch instead of one. Such a look changes nothing now until a rollout has ended well, all
  that changes machines takes turns with the rest, and `live.sh` has a part for it that failed before. The same change
  has a median of 0.10 ms now, and 3.4 ms at most.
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
  ports had stopped sending, and they were waiting to write a line. [What was found out about
  that](design.md#where-virtax-got-in-the-way).
- **A full disk under the worker held up fixes for minutes.** The builds of this project had filled the test host up to where
  [virtax lets no guest write any more](design.md#what-it-costs-a-cluster). The agent wrote each order to the machine's disk
  before anything else, and so it waited, and with it all that asked it. It was the host that was at fault, but a bug in the
  kernel is no less urgent on a full disk. `live.sh` now freezes a machine's file system and has it take a fix.
- **Getting ready took more from a database than the swap did.** 232 fixes were checked and linked by 16 threads at the
  usual priority. In the worst tenth of a second, a busy Postgres gave 290 to 360 answers instead of some 1,300. With those
  threads at the lowest priority it gives 590 to 640. It takes longer in return: 5 seconds instead of 2 to 4 on a machine
  that is never idle.
- **A machine that was stopped in its sleep looked as if the fix had brought it down,** if it had been put to sleep within a
  minute of the change. The first repair was not enough. It took the open trial off the disk, but did not see to it that the
  disk had that before the capture. `live.sh` stops such a machine in its sleep, and it said so.
- **Harm that came of an undo closed a machine for good.** It was marked as hurt, and what hurt it is not given to it again.
  But what had been asked of it was nothing at all, and that is part of whatever else is ever wanted. It is told to have
  fixes again.
- **`hotfix roll | head` ended in the middle of a rollout,** when nobody was there to print to any more.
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
