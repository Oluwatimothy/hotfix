# How it works

virtax gives its machines a kernel without a function tracer, and so without livepatch: there is no supported way to
replace a function in it. Hotfix brings its own. It has four parts, and each trusts the one before it as little as it
can.

| | runs | does |
|---|---|---|
| [forge](../crates/forge) | where the kernel can be built | makes a fix out of a commit, or refuses |
| [engine](../engine/engine.c) | in the machine's kernel | puts fixes in and takes them out, in one instant |
| [agent](../crates/agent) | in the machine, as a virtax guest service | keeps the kernel as it was ordered to be |
| [fleet](../crates/fleet) | anywhere that reaches the cluster | has every machine be as a directory says |

## The forge

**It works on what the compiler made, not on the patch.** A function in a patch may be inlined into forty others, and a
line in a header can move a member that a thousand functions use. The forge compiles every file that the change goes
into, twice, with the compiler image and the exact command lines of virtax's own kernel build, and compares the results
function by function: the code, what it refers to, and what the kernel's side tables (exceptions, alternatives, bug
entries, jump labels, lock prefixes, constants that are written in at boot) say of it. The functions that differ are the
ones to replace.

**It accounts for the rest.** What differs and is *not* taken along is where a fix goes wrong in silence: a table that
only boot reads, an init function that would have to run, a constant that somebody else has the address of, a string in
the assembler. So the forge goes through everything the two objects do not have in common, and each difference has to be
something the fix takes along or something that cannot matter to a kernel that runs. What it cannot place ends it. Some of
what that comes to:

- Types are compared in the compiler's debug information, in every file that the change goes into. That a file's code
  came out the same does not mean that what it leaves in memory still looks right to code that did not.
- A constant that changed goes along only if nobody keeps its address. The forge follows the address through each
  function that names it, over branches, exception fixups and jumps that the kernel is still to write, and refuses if it
  gets into memory, into a call or back to a caller.
- What a changed file becomes outside the kernel's own C (the vDSO, the EFI stub, what is assembled) has to stay the same
  to the last byte.
- Each part of a patch has to land in the function that it was made for. `patch` is content with lines that look alike.
- Nothing may refer to memory that was given back once the kernel had started.

**It checks that the kernel it built is the kernel that runs.** virtax pins the hash of its kernel image, so the build
gives the same image to the last byte. Each function that is to be replaced is also read side by side with the one in
that image, instruction by instruction. That is where the addresses of static functions and variables come from, too:
two statics of one name cannot be told apart by a symbol table, but they can by the code that uses them.

**It refuses what it cannot show to be safe,** and says why:

| refused because | why that matters |
|---|---|
| it changes a type | values with the old layout are in memory now |
| it changes data | the kernel has been using the old value since it started |
| it only runs at boot | the running kernel is past that |
| there is no room | the kernel rewrites its own code (a static key, an alternative) where the jump would go |
| it is always in use | the scheduler, a thread's main loop, and what stops the processors and writes to code are never empty |
| it is not only C | |

**It brings what is missing.** A commit out of the middle of a stable branch often does not apply, or does not compile,
without an earlier one. The forge takes as few of the earlier changes to the same files as will do, and finds the commit
that brought a missing name. What was brought along is listed in the fix as such.

The result is two kernel modules (the engine, and the new functions) that are linked but for where the kernel sits in
memory, with a manifest and an ed25519 signature over all of it. The kernel's `objtool` has checked the new code, since
the engine relies on its unwind data. If a kernel already has a change, or does not have the code it is to, the forge
signs a file that says just that, so that "nothing to do" can be told from "nobody looked".

Two fixes for one kernel may not change the same source file. The compiler takes a file as a whole: a caller may count on
the registers that its callee happens to leave alone. `hotfix forge NAME COMMIT COMMIT…` makes one fix of several
changes.

## The engine

One GPL module of about a thousand lines, with one file: `/proc/hotfix`. Write `+fix -fix` to it, and all of that happens
in one instant or none of it does.

1. **Is this the code?** Every byte of each old function is compared with what it was built as, apart from those that
   the kernel rewrites itself.
2. **Is anybody in there?** The stack of every sleeping task is walked with the kernel's reliable unwinder *while the
   machine runs on*. For each task that is clear, the engine notes how often it has been switched away from.
3. **The door.** A task that is inside a function about to change is given work to do on its way out of the kernel:
   wait at the door. Otherwise a busy function would never be empty, for one task is back in before another is out. A
   task that sleeps in there is woken as if by a signal, which is how livepatch does it. Nearly every system call is then
   begun again without the program knowing. A few, such as `epoll_wait`, answer `EINTR`, as they do to a program that was
   stopped and goes on.
4. **The pages.** After a capture or a wake, the first write to each page waits for the host, some 70 µs each time. So
   each page that is about to change gets one of its own bytes written over itself while the machine still runs on. With
   243 fixes that took the stop of a machine that had just been captured from 47 ms down to 1.6 ms.
5. **The stop.** The processors are stopped together. Only tasks whose count has moved since step 2 are walked again,
   so how long the machine stands still does not grow with how many tasks it has. If somebody is inside after all,
   nothing is written, and it starts over.
6. **The write.** Five bytes at each function become a jump. Non-maskable interrupts cannot be held off even now, and
   what they run may be just what is being written. So the first byte becomes a breakpoint, then the other four are
   written, then the first, and between the steps every processor drops what it has fetched. An interrupt that comes by
   meanwhile traps, and is sent on to the new function.

A fix that takes over from another of the same functions replaces it within the same stop, so there is no instant at
which neither is in force. Code is never unloaded: something may still point to it.

`/proc/hotfix` answers from the kernel's text as it is at the time of reading, not from what the engine remembers having
done. If anything else wrote over a jump, the function is reported as `lost`.

How long the machine stood still is taken from before the processors are told to stop until after they have all gone on.
That is a little more than any one of them lost.

## The agent

virtax starts it as a guest service: the machine's image needs nothing in it, and it speaks over virtax's own channel,
so the machine needs no network. It takes an order (the fixes that are to be in force, all of them, signed), has the
engine make it so, and then keeps it on the machine's disk. After a restart it does that by itself, before anybody asks.

It uses all three of virtax's hooks. virtax shows a machine as running after a wake, and captures it, only once the
agent has answered. **So a sleeping machine that is told of a fix is never seen running without it.** Nothing can be sent
to a machine that is asleep, so its order lies in a secret of virtax's that the machine gets as a file when it wakes, and
all machines that need the same one share it.

**A change is on trial for a minute.** The trial goes to the disk before the kernel is touched, together with the order
that it is of. If the kernel warns, faults or stalls in that minute, the machine is reported as hurt. If the machine goes
down, the agent finds the trial unfinished after the restart, and says so instead of putting the same thing in again. It
stays with that over any number of restarts, until something else is ordered.

A kernel that runs into a bug ends the thread it was working for and goes on. That thread may be the agent's, in the
middle of a change and with all of the agent's state locked. The agent watches for that, answers that the kernel ended it,
and starts anew.

**It says little, and never to the console.** What a service writes goes out through the machine's serial port, one trip
to the host for each character, and the kernel does not let go of the processor before the last one is out. One line that
named 243 fixes held up a database for 110 ms, a hundred times as long as putting them in. And a port that has stopped
sending makes whoever writes to it wait for ever, [as was seen here](#where-virtax-got-in-the-way). So the agent writes to
the kernel's log, which is memory (`dmesg` shows it), no line is longer than 240 characters, and there is one for each
change, not for each fix.

**It waits for no disk.** A guest's writes can take minutes, or not end at all, when the pool or the worker's disk is full.
So one thread of the agent does all the writing, in order, and nobody waits for it longer than 3 seconds. The kernel gets
its fixes all the same, and the machine is reported as fixed, but with a warning that a restart would lose them. Once the
disk takes writes again, so do they.

**It lets the machine go first.** To check and link hundreds of fixes takes a second of all processors. The threads that do
that have the lowest priority for up to 5 seconds, then the usual one, so that a machine which is never idle comes by its
fixes as well. When a machine starts or wakes, nobody uses it yet, and there is no such wait.

A fix can bring its own test, a small program that tries the fault. The agent runs it after each change. A kernel that
has the fix in force and still fails its test is reported as hurt.

## The fleet

What is wanted is a directory of fixes, and nothing else. A file that is put there is to be in force everywhere; one
that is taken away is to be undone everywhere. `hotfix roll` does that once. `hotfix serve` keeps doing it.

A rollout goes like this:

1. **Ask everyone.** Which kernel, which fixes. Nothing is changed.
2. **Rehearse.** For each kernel, one machine is captured, with its memory, and a copy of it started on a network that
   nothing leaves. The copy takes the fixes, runs on, gives them up and takes them again. If its kernel warns, crashes
   or does not answer, the rollout ends there, and no machine was touched. This is what virtax makes possible: the copy
   is not a test system that looks like production, but production as it was a second ago.
3. **Waves** of 1, 4, 16, 64 and so on, for each kernel by itself: that a fix went well on a hundred machines says
   nothing of the first one with another kernel. After each wave the machines run on for a while, and then *every*
   machine that was told so far is asked again, not only those of that wave. One that is hurt ends it all. The machines
   of one host take turns, so that their processors do not all have to stop at once.
4. **The sleepers** last. Their order is laid ready, or with `--wake` they are woken, changed, and put back to sleep.

A machine that was hurt keeps that mark. It is only ever told to undo things, until something else is wanted. To undo
everything is never refused, whatever came of it the last time.

**Machines do not wait for a rollout.** One stops halfway through, one is removed, one that slept is woken by its user,
one does not answer. So each is looked at once more right before its turn. One whose kernel nobody knows, for it slept
before it was ever asked, comes last, and is told only if the waves of the kernel that it turns out to have are that far
along. Those that do not answer are asked at the same time as each other, and nobody waits for them. A machine that is
gone, or that its owner stops, starts anew or puts to sleep meanwhile, is no harm: virtax writes down how a command ended
when it ended by itself, and nothing when somebody had the machine stop. One that goes down by itself soon after a change
is, and so is one that is woken with its order and does not answer.

`hotfix serve` follows virtax's events, so a machine that is created, woken or started again is seen to as that
happens. **Only what has been through a whole rollout is given out that way.** While the waves are still on their way, a
machine that is seen to on its own is only looked at, and gets the fixes once the rollout has ended well. Otherwise it
would be a way around the waves. A kernel that turns up for the first time has everything rehearsed on it, and begins its
own waves at one.

The order of a sleeper is a secret, named after the kernels that it is for and what is wanted of each. So one that was
laid ready for something that is no longer wanted can be told by its name, and is taken away before the next is laid.

It looks at what is on trial every two seconds, and at everything every thirty in case something went unheard.
After a hurt machine or a bad rehearsal it changes nothing more until the directory changes. An empty directory is taken
for a mistake: to take every fix away, one has to say so (`hotfix roll --undo-all`).

`hotfix bake` makes a new point from an old one, with the fixes in its memory, so that every machine made from it is
right from its first instruction.

Every state is one of six, and the words are meant exactly:

- **as wanted**: the kernel's text shows it, or did when the machine went to sleep;
- **ready**: it does not run, and will be as wanted once it wakes or starts;
- **still open**: something is wanted that nobody forged for its kernel;
- **not as wanted**, and why;
- **hurt**: its kernel has reported a fault since the change, or it went down;
- **left alone**: it brings a kernel of its own.

**What this does not see.** virtax does not say which kernel a machine has, so a sleeper is judged by what Hotfix saw when
it last ran. One that was stopped, started on a newer kernel and put to sleep, all while no Hotfix looked, is judged by
the old kernel until it wakes. Then its agent answers for itself. `hotfix serve` hears of each of these steps, and does
not have that gap.

A machine that its owner stops *by force* within a minute of a change looks, from the inside, like one that went down on
it. The agent takes it for that, and does without the fixes until something else is ordered. That is the safer way to be
wrong. One that is stopped *in its sleep* would look the same, for it never gets to end its trial. So the trial is off the
disk while a machine is being captured, and back on it once the machine runs on.

## What it costs a cluster

**A rollout captures one machine for each kernel.** virtax write-protects a machine's memory when it captures it, and
each page is copied as it is written to for the first time after that. The engine sees to its own pages before it stops
anything; what else the machine does is a little slower for a moment.

**A capture takes room in the storage pool**: at least two segments of 64 MiB for each disk, even when next to nothing
changed, and virtax does not merge layers. One rehearsal is nothing; hundreds of them on a small pool, as in a test, are.
A pool that is nearly full makes writes in the guests wait. So does the disk of a worker: virtax keeps 20 GiB of it free, or
2 % if that is more (`worker/storage/src/vhost/room.rs`), and lets no guest write below that.

**A wake takes about 175 ms longer** once a machine has the agent. virtax waits for the machine's init to answer, which it
does for any guest service with a wake hook, and then for the agent. [With fixes laid ready](measured.md#machines-that-sleep)
it takes longer still, as the machine is not shown as running without them.

## Where virtax got in the way

Five things cost some time, and may be of use to whoever works on virtax. All are in 0.1.21.

**A serial port can fall silent for good, and hang virtax's own `init` with it.** After one hibernation, 3 of 6 machines had
a `ttyS0` that never sent another character, with some waiting. The port of `vm-superio` 0.8 that virtax uses raises "ready
for more" only if it is not marked as raised already (`thr_empty_interrupt()`), so if that one interrupt gets lost there is
never another. The kernel's buffer of 4 KB then fills up, and everybody who writes to the console waits for ever. That was
Hotfix's agent first, and then `init`, which logs there: at the next wake two of the machines ran, but could not be managed
any more (`init does not answer yet`) until they were stopped by force. *Where the interrupt gets lost is not known.* The
restore is suspected: the port raises it again before the processors get their state back, which includes the interrupts
that are pending (`worker/vmm/src/vm/mod.rs`, in `set()`). But 39 more hibernations, idle and busy, did not bring it about
again.

**A machine that gets its first guest service before it runs never gets that service's files.** When a worker takes up a
machine that sleeps or comes out of a point, it notes every service that is configured by then as given
(`worker/bin/src/work.rs`, in `take()`). But the assets of the machine are those that it was captured with. `missing()`
then finds nothing to bring, not at the wake and not later. Taking the service off and setting it again does not help
until the machine is taken up once more without it. Hotfix sets its agent on such a machine only once it runs, and
`--wake` mends one that somebody else set too early.

**A copy has to have a net for each one that the original has.** Making a machine from a point without them is refused, so
a copy that is to reach nobody needs a network of its own. Hotfix makes one for each copy, with `Egress::Nothing`.

**virtax does not count points among those that use a secret.** A secret that a machine has as a file cannot be removed.
One that only the machine inside a point has can be, and a machine that is made from the point afterwards starts, but names
a secret that is gone. An order that waits in there would be lost that way, so Hotfix looks at the machines and then at the
points before it takes an old one away.

**A guest service that writes a long line stops one processor of the machine.** Its output goes to `ttyS0`, and the
interrupt handler for the emulated 8250 sends all that is waiting, one `outb` and one exit after another. 5.7 KB took
100 to 110 ms, in which nothing else ran on that processor. A console that takes a whole buffer at once ought not to have
that.
