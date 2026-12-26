# Giving mapped file pages back

What a process maps from a file stays in RAM until it unmaps it. The kernel
bounds that with a fixed share instead of taking pages back, so a large link
dies while most of what it holds could be read again from the disk. This plan
makes a file page something the machine lends: taken back when memory is
short, read again when it is touched.

It is done when a debug link of the tests kernel finishes in a 4 GiB guest,
when no fixed share bounds clean file pages, and when a machine whose working
set does not fit ends one process within ten seconds instead of stalling.

## What happens today

Measured on the host, `rust-lld` linking the debug tests kernel, at its peak:

| Memory | MiB | Can it be given back? |
|---|---|---|
| Input files, mapped read-only | 327 | Yes |
| Code | 17 | The libraries, yes. `exec` on SlopOS copies a program's own file into private memory |
| Its output, a writable shared mapping | 122 | Once written to the disk |
| Private memory | 179 | No, there is no swap |

The file pages are 466 MiB, against a share of at most 512 MiB in a 4 GiB
machine (an eighth of usable memory, `PinnedBytes`). A `rustc` maps up to
185 MiB more, and a build runs several.

- **Nothing takes a mapped page back.** `filemap` drops only *idle* sets,
  whole, once no process maps the file.
- **A refused file page kills.** `complete_file_fault` answers `Fatal` for a
  full share and for an empty allocator alike. An anonymous page would have
  reached reclaim and the OOM killer.
- **There is no reserve**, and no thread that works ahead.
- **Pages are lost track of already**, in six places
  (`KNOWN_ISSUES.md`), and a ring writes into pages it may only read
  (`CVSS.md`, SLOPOS-2026-0088).

## What the best systems do

Read from their sources and papers in December 2026.

| Question | What they do | What it teaches |
|---|---|---|
| Who frees? | Linux: a thread, and the allocating task when it falls behind. FreeBSD: a thread; the allocating task sleeps ([`vm_pageout.c`][fbsd]) | A thread. One place that frees is one place to get right |
| Which page? | A second chance on the CPU's *accessed* bit, everywhere. A page used once must not push out one used often, and code must not go first: that alone cut a 2 GiB kernel build's system time [by 15 %][exec] | Two ages, code kept longer |
| How is a page unmapped? | Linux, FreeBSD, Zircon: a reverse map from the page to its mappings. Windows: each process is trimmed on its own, and a page no process holds stays cached until it is reused ([Microsoft][ws]) | Two designs; the choice is below |
| When may the frame be reused? | After every CPU dropped its translation. Linux took pages out of its cache before that flush for eleven years, and another CPU could read stale data; [fixed in December 2026][tlbfix] | Flush first, then remove, then free |
| What of a written page? | Never written out from the reclaim path: poor I/O, and a filesystem lock may be held ([Linux][wb]) | Another thread writes, reclaim only asks |
| When is memory out? | "Nothing could be freed" is not enough. Without swap a machine rereads its own code forever, each read counting as progress ([Weiner][thrash]). Linux's tools answer with the share of *time* lost, [60 % over 30 s][oomd]. XNU counts pages that come straight back, with [different numbers for each kind of disk][phantom] | Measure time lost, from the first day. It needs no number per disk |
| Newest policies? | MGLRU, S3-FIFO and CLOCK-Pro each win some loads; [no policy wins all][cacheext]. On kernel builds in 2 to 3 GiB, Linux's two policies ended [within 2 s of each other][builds] | Simple is enough. Being safe and never stalling is what sets systems apart |

**World class here** means four things: no stale read and no lost write, ever;
no stall that nobody ends; no fixed limit while memory is free; and no cost
while memory is plenty.

## The design

**Trim by process, free by file.** Two steps that never run as one:

```mermaid
stateDiagram-v2
    [*] --> Mapped: a fault reads it
    Mapped --> Mapped: used since the last look
    Mapped --> Cached: not used, the process loses it
    Cached --> Mapped: touched again, no disk read
    Cached --> Quiet: no process maps it
    Quiet --> Mapped: touched again
    Quiet --> Gone: every CPU flushed since
    Gone --> Mapped: read from the disk
```

1. **Trim.** Under one process's lock, look at each leaf that holds a set's
   page. Used since the last look: clear the accessed bit and mark the page
   young in its set. Not used: remove it from this process, and the leaf's
   reference goes with it.
2. **Free.** Under `FILEMAP`, a page whose only reference is the set's own is
   in no page table. It becomes *quiet* and joins a batch, whose epoch is read
   after the last count. When a later pass finds it quiet without a break
   since, and `quiesce::all_acked_after(epoch)`, it leaves the set and its
   frame is freed.

### Why not a reverse map

Linux finds a page's mappings from the page. SlopOS has the other half
already: a leaf *owns* a reference on its frame, so the count says whether
anybody maps it.

| | Reverse map | Trim by process |
|---|---|---|
| New state | Per file, every mapping of it, kept through `mmap`, split, `fork`, exit | One mark in the leaf |
| Locks | File, then several processes: the reverse of what `release` does today, so trylocks and skips | One process, then `FILEMAP`: today's order |
| A wrong guess | Read again from the disk | Usually a fault with no read |
| A page many processes map | One walk frees it | Each process must be trimmed first |

The last line is the price. A library many processes use is also one that
should stay. If trimming ever costs more than 5 % of one CPU under a steady
build, or shared pages keep a pass from its target, add the reverse map then;
the free step does not change.

### Rules

1. **Whoever uses a set's page holds a reference on its frame**, taken under
   `FILEMAP`: a fault, a neighbour it maps, a writeback job. Today they carry
   bare addresses, which is safe only while no set in use loses a page.
2. **Quiet ends with every lookup, and so does the page's place in its batch.**
   A page found, mapped, trimmed and quiet again waits for the epoch of its new
   batch. The old one, already answered, says nothing about the second mapping.
3. **A page leaves a mapped file's set only after every CPU has flushed since
   it was last mapped.** Then no CPU reads the old frame after a `write(2)` or
   a refault has put newer bytes elsewhere. The allocator's quarantine does
   not give this: it protects the frame's next owner, not this file's readers.
   A set no process maps has no reader, so there the quarantine is enough.
4. **Only what can be read again is freed.** Until phase 5 that is a matter of
   the whole set: never one that is `dirtyable`, or that owes a writeback or
   has one in flight. `dirtyable` outlives the mapping that set it: a store
   stays unwritten after its writer has unmapped or made the range read-only.
   Forgetting a set takes only its key. It keeps `dirtyable`, its charge and
   its hold on the inode, so a clean page of it can be freed and read again
   like any other. A set forgotten by a truncate is never written back, by
   anybody: the file under it is another one now. What was stored in it stays,
   charged to its owner, until its last mapping goes, and is then dropped.
5. **A trim takes only a leaf marked as a set's**, and until phase 5 only one
   without the right to store. The mark is the last free software bit of a
   leaf. A `fork` copies it, breaking copy-on-write drops it. A private copy
   looks like a set's page in every other way, and removing one would lose
   what the process stored.
6. **Nobody waits for memory holding what memory's return needs**: an I/O
   stripe, a mount, an address space. A fill that finds no frame gives its
   stripe up, returns, and the wait happens in the fault's outermost frame.
7. **`reclaimd` waits for nobody.** It skips an address space another CPU is
   reading and a mount that is busy, allocates nothing, does no I/O, and holds
   no lock while an epoch closes.
8. **No hold is long.** At most 128 leaves or 512 slots, then every lock is
   dropped. Both holds run with interrupts off.
9. **Every wait has an end that needs nobody's progress.** A task without its
   page after five seconds stops waiting and decides. A time limit may call
   the killer. It never proves a frame safe to reuse.

### Choosing pages

A page's flags live in the low twelve bits of its slot in the set's index,
which are zero in a frame's address: *young*, *active*, *code*, *quiet*,
*returned*, later *dirty*. A freed page leaves its eviction stamp in the empty
slot, *returned* beside it. Epochs are compared whole and are kept with their batch, never cut to
fit a slot. A batch is 4096 pages, and four can wait at once, in a buffer made
at boot: with ticks closing the epochs, one alone would free at most 0.8 GiB/s.

- **A sighting** is an accessed bit found set, or a fault on the page itself.
  A neighbour mapped with it is not seen. The bit is also collected when a
  leaf is unmapped, in batches, or the libraries of a `rustc` that lives one
  second would look unused.
- A page is looked at once per closed epoch at most: the bit is cleared
  without a flush, so a CPU may not set it again until then. The leaf a fault
  was for is installed with its bit set, so a page the kernel brought in and
  has not touched yet is not the first to go.
- A data page becomes *active* on its second sighting, a code page on its
  first. A page read ahead that nobody touched goes first.
- A page read again whose stamp is no older than the number of file pages in
  memory is active at once: it was evicted too early.
- One clock hand walks the sets, idle ones included. An active page costs one
  more lap. Active code is taken only when a full lap found nothing else, and
  after such a lap the hand takes what it meets.
- A set that lost every page keeps its index, for the stamps, until its slot
  is needed.

### When memory is really out

The killer runs in the task that is short, with that task's rights, as today.
Three things bring it there:

| Fact | Test |
|---|---|
| Nothing left | Two laps, two closed epochs apart, met nothing to trim, free or wait for. `reclaimd` asks for those epochs whether or not a page needs them |
| Too slow | The task has waited five seconds (rule 9), counted from its first refusal through every wake: whatever was skipped, busy or on its way did not come |
| Thrashing | In two windows of four seconds, one after the other, the tasks that lost time to memory lost more than 60 % of their own to it |

**Time lost** is waiting for `reclaimd`, and bringing back a page that *had
come back before* and was evicted no longer ago than the number of file pages
in memory, by its stamp, whether that runs or waits for a disk. The first
return is not counted: that is a build changing phase and reading its
libraries again. The second is a circle, however slowly a disk turns it. Only
the tasks that lost time are counted, so seven busy ones do not hide one that
is stuck. A slow disk, a fast one and a base served from memory need no
numbers of their own.

All three skip the reclaim that `oom::out_of_memory` does first. It answers
"try again" whenever one page came back, which another CPU may take, and so it
could answer for ever. The task tries its own allocation once more, then
chooses. When nobody may be killed, a thrashing task goes on, slowly; one that
has no page ends, as today. A kill starts the windows again, and the five
seconds of every task that waits: the victim's frames come back only after
their epochs, and one shortage must not take two.

For a shortage of frames the victim is weighed by what its end brings back:
its resident pages, less its marked leaves, a second count kept beside the
first, plus the `dirtyable` pages charged to it. So a clean file page counts
for nobody and a written one for its owner alone. A shortage of commit keeps
weighing promises.

## Phases

Each lands alone and leaves the tree better. Sizes as in the roadmap.

### 1. Keep track of every page (L)

No reclaim yet. Every row is a hole, a lost write or a death today, and
reclaim would make each routine.

| What | Change |
|---|---|
| SLOPOS-2026-0088 | **First, on its own.** Under the address space's lock, a pin takes only a present leaf that is writable, not copy-on-write, and in no shared file mapping. It brings nothing in: its callers hold the ring's lock |
| Leaves and jobs | Rule 1. A writeback job is taken under the stripe, in fixed batches from a buffer made at boot. "Nothing to write" and "no memory" are different answers |
| `write(2)` | One function holds the stripe over the look, the filesystem's write and the copy into the pages present, for as many bytes as the filesystem took. A file mapped only read-only stays clean. A write past the end first zeroes the old last page's tail, which a mapping may have written |
| Truncate, `O_TRUNC` | One hold of the stripe over all of it. Growing forgets nothing and zeroes the old last page's tail. Shrinking writes back what the new size keeps and stops if that fails, changes the size, and only then forgets the set. A live mapping keeps the pages it has, as today, and one it lacks is now read from the file as it is, or refused past the end. So no leaf has to be found and removed |
| Unlink, rename over | The filesystem is told what the caller expects to remove, an inode or nothing, and checks that and the last link under the lock that removes it. If it is another, nothing has changed, the set neither, and the caller starts again. A set in use holds its inode once through `vfs::orphan`, so its pages can still be read; an idle set holds nothing. `mmap` keeps the open file itself, not its number, until that hold stands. An idle set used again takes it again, and a `fork` takes it when it copies the parent's map, not later. When the last mapping of an unlinked file goes, its set is written back if a descriptor still holds the inode, then dropped, never parked. The filesystem drops any set still under an inode's number under the lock that frees it, before the number can be given again: the mount's lock and then `FILEMAP`, which the header of `filemap.rs` has the other way round |
| A thread for released sets | Written back, holds given up. Today that is ext4's flusher, which a boot without a writable ext4 does not have. An unmount waits for it and fails if a write does; a lazily unmounted filesystem ends only after it |
| Seal | Refused while a writable mapping lives, as today; otherwise writes the set back and seals under one hold of the stripe, by every path to a seal |
| Errors | A frame shortage stays one from ext4 and from the page tables to the fault, where it reaches reclaim and the killer. A full share does not: killing somebody would not empty it. It stays an error of that process |
| Futex | `futex_wait` and `futex_requeue` read their word under a bucket's lock, where an absent page is `EFAULT`: drop the lock, bring it in, look again, a bounded number of times. Audit every other `FileIo::Refuse` |
| Epochs | A frame freed while an epoch closes leaves the quarantine early (`KNOWN_ISSUES.md`), and a request made while one closes is lost |

What stays different from Linux, as today: after a truncate that shrinks, an
old mapping does not see the file's new bytes in pages it already has, and its
stores reach nobody.

### 2. Take pages back, under today's ceiling (L)

Clean pages keep a ceiling of a quarter of memory. What changes is what
happens there: instead of being refused, a fault wakes `reclaimd`, waits, and
is served. That alone lets the 4 GiB link finish, 327 of its 466 MiB being
clean, and it tries the protocol while the rest of memory is untouched.

- **OSTD**: one cursor operation that offers a leaf with its accessed bit, and
  keeps it, clears the bit or takes the frame, with an atomic exchange. The
  cursor proof covers it. The mark of rule 5.
- **`reclaim-core`**, an I/O-free crate: ages, the clock, stamps and the
  killer's tests, as arithmetic on plain values with the time passed in.
- **`reclaimd`**, a `KernelIo` thread, started at boot or the boot fails. The
  table of such threads holds eight and may already be full on a laptop, so it
  grows, by phase 1's thread too.
- **Two ceilings, one for each kind.** The pages of `dirtyable` sets, which
  nobody can take back yet, are counted apart: an eighth of memory for one
  owner and a quarter for all, refused beyond as today. So a full clean
  ceiling always holds pages that can go, and it never calls the killer. After
  five seconds, or once the thrashing test is met while the allocator still
  has frames, the fault goes over the ceiling. The killer is for an allocator
  that has none.
- **Charges.** A clean page is charged to nobody. The first writable mapping
  charges the set's pages to its owner and is refused if they do not fit,
  after `reclaimd` has emptied what it can. A `fork` moves no charge it cannot
  pay, and is not refused. `RLIMIT_MEMLOCK` keeps today's default.
- **The killer**, with its three tests and the new weight, in the same series,
  never after it: reclaim without the thrashing test turns a failed build into
  a frozen machine.
- An empty allocator asks `reclaimd`, and waits, before the killer.

### 3. A memfd of single frames (M)

A memfd takes its whole size, up to 64 MiB, as one block, and every window is
one. Once files fill memory that block will not exist. It is backed by single
frames, in one change with everything that computes an address from its first:
the mapping, a shared futex word (which takes its offset from the region, kept
through a split), and presenting to the screen, which copies page by page from
frames it holds. Every other allocation of several pages is listed with what
it does when refused; what must be contiguous for a device is taken at boot.

### 4. Let files fill the memory (L)

Drops the clean ceiling.

- **A reserve in the allocator itself.** An allocation says whether it is for
  a user page or a fill, and below the reserve those are refused, one frame or
  a batch, in the same step that takes the frame. Prefaulting gives up
  quietly. Faults return the refusal to where rule 6 lets them wait. `exec`
  takes every frame the new image needs before it gives up the old one, since
  after that there is no caller to return to.
- **The block cache** below the wake level replaces its oldest clean block
  instead of growing. A transaction that finds no clean block may use the
  reserve.
- **Levels**, as shares of usable memory:

| Level | Share | At 4 GiB | Below it |
|---|---|---|---|
| Target | 3 % | 120 MiB | `reclaimd` works until here |
| Wake | 2 % | 80 MiB | `reclaimd` starts |
| Reserve | 0.5 %, at least 4 MiB | 20 MiB | Only the kernel, the block layer and ext4 allocate |

The levels buy time, not speed: 60 MiB between wake and reserve is what may be
taken before the first page is back. That takes two epochs to leave the set
and today two more in the allocator's quarantine, some 40 ms. A frame that has
passed rule 3 skips the quarantine. Below the reserve `reclaimd` interrupts
every CPU twice, sleeping with a limit in between, instead of waiting for
ticks. The interrupt flushes and stores its answer, nothing else: it also runs
inside a spin on the allocator's lock, so closing the epoch and handing frames
back stay with `reclaimd`. The batches are sized by what this measures.

`mem.commit`'s default falls from all of usable memory to what remains after
the target level, the kernel's own measured share and a floor for file pages.
Pages a `fork` shares are still nobody's promise; the killer stays for them.

### 5. Written pages (L)

The output of a link: 122 MiB here, 4.3 GiB for [a debug Clang][mold]. Rule 4
becomes a matter of one page: it may go when it is not dirty and not being
written. Rule 5 lets go of its second half: a trim takes a leaf that may store
too, and its dirty bit with it, or a set whose every page is mapped for
writing could never be cleaned.

- **The kernel sees the first store.** A writable shared page is mapped
  read-only and marked; the store faults, the page becomes dirty, and only
  then does the leaf allow it. That is a new kind of fault: a present leaf
  that is not copy-on-write. The trap and the kernel's own copies both serve
  it, and `mprotect`, `fork` and fault-around leave the gate closed. A page
  nobody stored to is never written, so a hole in the file stays one.
- **No leaf goes without its dirty bit.** A trim, `munmap`, `exec`,
  `MAP_FIXED` and exit all move it to the page before they release the set;
  exit needs a walk for it. `protect` changes a leaf with a compare-exchange,
  or a bit set in between is lost.
- **Dirty is cleared before the copy, never after**, and only for a page no
  CPU can still write: unmapped, with rule 3's epochs behind it. A store that
  comes during the write is a new debt.
- `fsync`, `msync` and `sync` write every page that is dirty or that a leaf
  may still write.
- **Writers wait** once dirty pages pass 20 % of free and file memory. The
  wait asks `reclaimd` to trim dirty pages first, those mapped for writing
  included, and the writer to write them. It ends when one is clean or after
  five seconds, and the store goes on: the limit slows a writer down, and what
  it fills beyond is the killer's to judge.
- **A failed write loses nothing a process can still reach.** While any
  mapping of the file lives its page stays, dirty, though it is in no page
  table. Short of memory: tried again. The disk refused it: the inode keeps
  the error until one `fsync` or `msync` reports it, and from then on a first
  store to another of its pages ends the task, as a full disk does on Linux.
  The page is dropped only when the last mapping is gone, or a disk gone
  read-only would hold memory no kill frees.
- Phase 1's thread does the writing.
- Then the last fixed share goes for every page that can be written. Stored
  pages of a set forgotten by a truncate, those the disk refused, and those of
  a file in `ramfs`, which lives in memory anyway, keep it and are not counted
  in the 20 %. `RLIMIT_MEMLOCK` means locked memory.

### 6. Mappings past 256 MiB (S)

A set's index is one allocation, so the mapped part of a file cannot span
more. Split it into chunks of 512 slots. A debug LLVM library needs this,
whatever the machine's memory.

## How it is proved

CI gains no long test. The kernel tests share the file map's fixture (512 KiB
on a memory device); together they stay under one second.

| Check | Where | What it catches |
|---|---|---|
| Each row of phase 1, as a test that fails before its change, stopped at a hook between the two steps that race | the suite | That bug |
| `reclaim-core`: ages, stamps, the killer's tests, with the clock passed in | `just test-host` | A healthy build killed: a linker's first read beside new `rustc`s, libraries read back once for three seconds in each window. A stall not seen: on a slow disk, from memory alone, or one stuck task beside seven busy ones |
| A model of one page and one file: fault, trim, free, write, truncate, unlink, waiter, stripe, writer, killer. Every state reachable with two tasks and one `reclaimd`, states merged | `just test-host` | A stale read, a lost write, a frame freed twice, a wait nobody ends |
| Rules 1 to 5, one kernel test each, epochs closed by hook | the suite | The same in the code: a fault holding a page that is freed; both ways a store outlives its writable mapping; a fork's copy |
| Rule 3 again with real flushes: one CPU's answer held back, and the page must not leave until that CPU has flushed | the suite | A flush only claimed. The hook marks CPUs flushed that are not |
| Rules 6 to 9: a waiter while an address space is held on every lap, while quarantine never empties, while threads are frozen | the suite, the five seconds set short by hook | A wait that needs somebody's progress |
| A mapping four times the ceiling, set low by hook, read twice with checksums, and one named page seen to go and come back | the suite | Wrong bytes; a pass that frees nothing, or other memory instead |
| Which process is chosen, and the count of marked leaves against a full walk | the suite | A victim weighed wrongly |
| Phase 5: every page dirty and mapped for writing, a writer waits and goes on; a write refused by the device | the suite | A writer nobody wakes; bytes dropped under a live mapping |
| Each rule removed in turn | by hand, before its phase lands | A test that proves nothing |
| `QEMU_MEM=4G just test-selfhost`, parallel builds at 3, 4 and 6 GiB, and a build that cannot fit | by hand | The goals: it finishes, or one process ends within 10 s. The numbers for the levels, the windows and the 60 % |

Measured before and after, with memory to spare: a file fault, an anonymous
fault, `fork`, exit, `unlink`, and the suite's total time. Under pressure,
`reclaimd`'s share of one CPU, for the reverse-map decision. A console command
frees N pages on demand. New counters in `sys_info` take the next interface
number.

## Left out, and what it costs

| Not built | The cost |
|---|---|
| Swap, compressed memory | Private memory still ends in a refusal or a kill |
| Many generations, page-table walks by region | Coarser ages, more work per page with many large processes |
| Reclaim inside the allocating task | A burst waits for the thread instead of helping it |
| Memory limits by person or by group | One person's build can push out another's cache |
| A mapping that follows a truncate | A difference from Linux for a file cut and rewritten while mapped |
| Pinning (`mlock`) and hints (`madvise`) | A program cannot say what it needs; the roadmap has `madvise` in milestone 5 |

[fbsd]: https://github.com/freebsd/freebsd-src/blob/main/sys/vm/vm_pageout.c
[ws]: https://learn.microsoft.com/en-us/windows/win32/memory/working-set
[exec]: https://patchew.org/linux/4b921ed528c483e13c9e22d1ae44ba58b4a15b0b.1784096432.git.baolin.wang@linux.alibaba.com
[tlbfix]: https://kernelthread.org/t/20261201-file_folio_flush-v2-0-994d587aec8e@kernel.org
[wb]: https://github.com/torvalds/linux/commit/ee72886d8ed5d9de3fa0ed3b99a7ca7702576a96
[thrash]: https://lkml.iu.edu/hypermail/linux/kernel/1908.0/07071.html
[oomd]: https://www.freedesktop.org/software/systemd/man/latest/oomd.conf.d.html
[phantom]: https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/vm/vm_phantom_cache.c
[cacheext]: https://www.asafcidon.com/uploads/5/9/7/0/59701649/cache_ext.pdf
[builds]: https://lkml.iu.edu/hypermail/linux/kernel/2611.2/24765.html
[mold]: https://arxiv.org/html/2608.23228
