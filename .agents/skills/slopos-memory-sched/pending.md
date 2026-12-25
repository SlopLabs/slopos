# Not yet in the docs

- **No CPU exception a program raises stops the machine.** A divide error and
  an unmasked x87 or SSE exception end it with `SIGFPE`, a stack or segment
  fault and an alignment check with `SIGBUS`, a debug trap with `SIGTRAP`. As
  for `SIGILL` and a general-protection fault, a handler the program
  installed does not run. The machine check alone stays the machine's.
- Pages to bring up: `architecture/privilege-separation` ("Not every fault is
  handled that way yet") and `status/known-limitations` ("A program's divide
  error stops the machine").
