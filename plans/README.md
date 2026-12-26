# SlopOS Plans

This directory holds only live proposals and open work, written statelessly
against the current tree: a plan describes what to build and why, never what
was already built or how the plan evolved. When part of a plan lands, remove
that part and re-baseline the rest; when nothing remains, delete the plan.
Git history preserves the record. Stable public documentation lives in the
sibling docs repo.

Even live plans can carry stale paths after refactors — verify paths before
editing.

## Current Files

| Document | Scope |
|----------|-------|
| `ROADMAP.md` | The order of everything: eight milestones, each with its features, sizes and exit test, and the decisions they rest on |
| `KNOWN_ISSUES.md` | Working notes on open issues; verify before using as source of truth |
| `ci-latency.md` | Where CI's wall clock goes, the lane rule that bounds it, and the cold-build work still open |
| `self-hosting-on-hardware.md` | Developing SlopOS on an installed machine: how a kernel and a base are replaced and tried there, the rules every change keeps, what is left (testing without a host, userland that still waits for a boot) and what turns on at v1 |
| `memory-reclaim.md` | Taking mapped file pages back when memory is short, in six phases: every page kept track of, trimming and freeing under today's ceiling, a memfd of single frames, files filling the memory, written pages, mappings past 256 MiB; with what other systems do and how each rule is checked |
| `self-build.md` | A spike: the research that decides how SlopOS builds its own compilers, toolchain programs and install medium, to be replaced by the plan it leads to |
| `tests-without-a-host.md` | A spike: the research that decides how the kernel's tests run on hardware and the userland tests under a runner of their own, so `just test` needs no host, to be replaced by the plan it leads to |
| `linux-interfaces.md` | The 54 private calls, each with a verdict: 26 move to an interface Linux defines, 8 to userland, 2 are deleted and 18 stay. Eight phases in order, the first (`/dev/kmsg`) done; then the resolver, `/proc`, `/sys/block` and efivarfs, evdev, DRM/KMS, io_uring, rtnetlink, each one interface number, with what it serves, what it costs the kernel and how it is checked |
| `installed-software.md` | Every installed program as an image under `/opt`: an install at the speed of the disk, images offered to a root with nobody to approve, the apps SlopOS ships as one, no shared directory a person writes on a search path, an image identified by its name and its signer, no fixed number of images and package as the word for it, all done |

What has landed is described in the docs repo, the skills under
`.agents/skills/` and the code, not here.

## When To Promote A Plan

Promote durable content into the public docs repo when it describes a stable
public architecture, ABI, verification contract, or developer workflow.
