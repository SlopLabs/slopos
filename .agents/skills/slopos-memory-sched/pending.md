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
- Pages to bring up: `architecture/privilege-separation` ("Not every fault is
  handled that way yet"), `status/known-limitations` ("A program's divide
  error stops the machine") and `architecture/resource-accounting` (the
  "Disk blocks" row and the paragraph under it).
