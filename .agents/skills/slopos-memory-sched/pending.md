# Not yet in the docs

- **No CPU exception a program raises stops the machine.** A divide error and
  an unmasked x87 or SSE exception end it with `SIGFPE`, a stack or segment
  fault and an alignment check with `SIGBUS`, a debug trap with `SIGTRAP`. As
  for `SIGILL` and a general-protection fault, a handler the program
  installed does not run. The machine check alone stays the machine's.
- **No limit on what one process writes to a disk.** ext4's reserve
  (`s_r_blocks_count`) is what a full disk leaves the system. A per-process
  ceiling was forgotten when the process ended, so it bounded no one; a quota
  would be a person's, kept on the disk.
- **A ceiling has a soft and a hard half, and a started program has its
  spawner's.** `setrlimit` moves the soft one up to the hard one, which only
  comes down. They differ for descriptors alone: 1024, raisable to
  `MAX_PROCESS_FDS` (4096), which is also the most `poll` and `select` take.
  A person's processes hang from the person's account, so `spawn` copies the
  ceilings (`quota::inherit_limits`); a fork's row gets them as it is made.
- A descriptor table starts at 64 numbers and doubles, off its lock
  (`lock_table_with_room`, `lock_table_holding`); a number leaves it only
  through `FileTableSlotInner::take`.
- Address space is 32 GiB a process. The machine holds 16384 open files, 1024
  memfds, 1024 `AF_UNIX` sockets, 1024 TCP connections (64 a shard) and 64
  TCP listeners.
- **No process holds more than half of a table the machine shares.** A pipe,
  a memfd and each `AF_UNIX` or `AF_INET` socket is a `TableSlot`, 512 of them
  together a process (`ENFILE`). The charge sits where the place is held: in
  the memfd's own object, since a mapping outlives its descriptors, and with
  the client for a connection not accepted yet. A new fixed table charges it.
- Pages to bring up for these: `architecture/memory`, `abi/syscalls` and
  `architecture/userland-windowing` (64 memfds),
  `architecture/resource-accounting` (the `RLIMIT_` table),
  `architecture/networking`.
- Pages to bring up: `architecture/privilege-separation` ("Not every fault is
  handled that way yet"), `status/known-limitations` ("A program's divide
  error stops the machine") and `architecture/resource-accounting` (the
  "Disk blocks" row and the paragraph under it).
- **An epoch closes under the buddy lock**, in the hold that rotates the
  quarantine, so no free lands between the two. `request_advance` names the
  epoch it wants closed; a close does not swallow a request for the next.
- **A fault holds the frame it maps** (`UFrame` from `FileMapOps::fault_page`
  and `resident`), not the set's word for it.
- **A file fault that finds no frame is out of memory**, like any other: it
  reaches reclaim and the killer, whether the file read, the page tables or the
  page itself went short. A full share of clean pages is waited for; one of
  written pages ends the process.
- **`fork` takes the child's references on files and memfds under the parent's
  lock** (`ForkedBacking`), and gives them back if the fork fails.
- **A futex word under a bucket's lock may be absent**: the lock is dropped, the
  page brought in, and the word read again.
- **A leaf over a page set's frame is marked** (`SOFTWARE_SET_PAGE`, PTE bit
  11, the last free software bit). A fork copies the mark, a copy-on-write
  break drops it. Only a marked leaf the process cannot store through may be
  taken (`user_mappings::age_set_pages_4kb`).
- **`reclaimd` takes clean file pages back** (`fs/src/filemap/reclaim.rs`), in
  two steps: `process_vm::trim_file_pages` takes unused leaves from processes by
  their accessed bit, and a page whose only reference is its set's is freed once
  every CPU has flushed since it was last mapped. It does no I/O and waits for
  nobody. Whoever holds a set's page across a sleep holds its `UFrame`.
- **So a read-only file page a process has touched may be gone again.** A copy
  under a spinlock or a preemption guard cannot bring it in: make the page
  present for writing first, or let the lock go and look again.
- **Clean and written pages have a ceiling each**, a quarter of usable memory. A
  clean page is charged to nobody. A set a writable shared mapping has touched
  keeps its pages and is charged to the writer (`PinnedBytes`). A fault at the
  clean ceiling waits, and goes over it after five seconds.
- **The killer weighs frames without file pages the victim cannot store to**
  (`VmSpace::revocable_pages`), and has a third trigger, `Thrashing`: two
  windows of four seconds in which the tasks short of memory lost over 60 % of
  their time to it (`mm/src/pressure.rs`, `reclaim-core`).
- The table of `KernelIo` threads holds 12 (`MAX_KERNEL_IO_STOPS`).
