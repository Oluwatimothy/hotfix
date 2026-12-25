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

**It checks that the kernel it built is the kernel that runs.** virtax pins the hash of its kernel image, so the build
gives the same image to the last byte. Each function that is to be replaced is also read side by side with the one in
that image, instruction by instruction. That is where the addresses of static functions and variables come from, too:
two statics of one name cannot be told apart by a symbol table, but they can by the code that uses them.

**It refuses what it cannot show to be safe,** and says why:

| refused because | why that matters |
|---|---|
| it changes a type | values with the old layout are in memory now. Layouts are compared in the compiler's debug information, not guessed from the patch |
| it changes data | the kernel has been using the old value since it started |
| it only changes what runs at boot | the running kernel is past that |
| there is no room | the kernel rewrites its own code (a static key, an alternative) where the jump would go |
| it touches what the move itself runs through | the code that stops the processors and writes text cannot be replaced by means of itself |
| it is not only C | |

**It brings what is missing.** A commit out of the middle of a stable branch often does not apply, or does not compile,
without an earlier one. The forge takes as few of the earlier changes to the same files as will do, and finds the commit
that brought a missing name. What was brought along is listed in the fix as such.

The result is two kernel modules (the engine, and the new functions) that are linked but for where the kernel sits in
memory, with a manifest and an ed25519 signature over all of it. The kernel's `objtool` has checked the new code, since
the engine relies on its unwind data. If a kernel already has a change, or does not have the code it is to, the forge
signs a file that says just that, so that "nothing to do" can be told from "nobody looked".

## The engine

One GPL module of 840 lines, with one file: `/proc/hotfix`. Write `+fix -fix` to it, and all of that happens in one
instant or none of it does.

1. **Is this the code?** Every byte of each old function is compared with what it was built as, apart from those that
   the kernel rewrites itself.
2. **Is anybody in there?** The stack of every sleeping task is walked with the kernel's reliable unwinder *while the
   machine runs on*. For each task that is clear, the engine notes how often it has been switched away from.
3. **The door.** A task that is inside a function about to change is given work to do on its way out of the kernel:
   wait at the door. Otherwise a busy function would never be empty, for one task is back in before another is out. A
   task that sleeps in there is woken as if by a signal, which is how livepatch does it: its system call is begun
   again, and the program does not notice.
4. **The stop.** The processors are stopped together. Only tasks whose count has moved since step 2 are walked again,
   so how long the machine stands still does not grow with how many tasks it has. If somebody is inside after all,
   nothing is written, and it starts over.
5. **The write.** Five bytes at each function become a jump, and the processors go on after a `sync_core()`.

A fix that takes over from another of the same functions replaces it within the same stop, so there is no instant at
which neither is in force. Code is never unloaded: something may still point to it.

`/proc/hotfix` answers from the kernel's text as it is at the time of reading, not from what the engine remembers having
done. If anything else wrote over a jump, the function is reported as `lost`.

How long the machine stood still is taken from before the processors are told to stop until after they have all gone on.
That is a little more than any one of them lost.

## The agent

virtax starts it as a guest service: the machine's image needs nothing in it, and it speaks over virtax's own channel,
so the machine needs no network. It takes an order (the fixes that are to be in force, all of them), keeps it on the
machine's disk, and has the engine make it so. After a restart it does that by itself, before anybody asks.

It uses all three of virtax's hooks. virtax shows a machine as running after a wake, and captures it, only once the
agent has answered. **So a sleeping machine that is told of a fix is never seen running without it.** Since nothing can
be sent to a machine that is asleep, its order goes into the agent's configuration, which init hands over as the machine
wakes.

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
3. **Waves** of 1, 4, 16, 64 and so on. After each, the machines run on for a while and are asked again. One that is
   hurt ends it all.
4. **The sleepers** last. They get their order in their configuration, or with `--wake` are woken, changed, and put back
   to sleep.

`hotfix serve` follows virtax's events, so a machine that is created, woken or started again is seen to as that
happens, and it looks at everything every 30 seconds in case something went unheard. After a hurt machine or a bad
rehearsal it changes nothing more until the directory changes. An empty directory is taken for a mistake: to take every
fix away, one has to say so (`hotfix roll --undo-all`).

`hotfix bake` makes a new point from an old one, with the fixes in its memory, so that every machine made from it is
right from its first instruction.

Every state is one of six, and the words are meant exactly:

- **as wanted**: the kernel's text shows it, or did when the machine went to sleep;
- **ready**: it does not run, and gets it as it wakes or starts;
- **still open**: something is wanted that nobody forged for its kernel;
- **not as wanted**, and why;
- **hurt**: its kernel has reported a fault since the change;
- **left alone**: it brings a kernel of its own.

## Where virtax got in the way

Two things cost some time, and may be of use to who works on virtax. Both are in 0.1.21.

**A machine that gets its first guest service before it runs never gets that service's files.** When a worker takes up a
machine that sleeps or comes out of a point, it notes every service that is configured by then as given
(`worker/bin/src/work.rs`, in `take()`). But the assets of the machine are those that it was captured with. `missing()`
then finds nothing to bring, not at the wake and not later. Taking the service off and setting it again does not help
until the machine is taken up once more without it. Hotfix sets its agent on such a machine only once it runs, and
`--wake` mends one that somebody else set too early.

**A copy has to have a net for each one that the original has.** Making a machine from a point without them is refused, so
a copy that is to reach nobody needs a network of its own. Hotfix makes one for each copy, with `Egress::Nothing`.
