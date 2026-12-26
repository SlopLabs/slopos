# Roadmap

What SlopOS builds next and in what order. No dates: a milestone is over when
its exit test passes. A row that lands is removed; a row that is started and
is L or larger gets a plan of its own, named here.

Sizes: **S** one change, **M** a few, **L** a plan with phases, **XL** several
plans. *(KI)* is an entry in `KNOWN_ISSUES.md`, *(LI n)* a phase of
`linux-interfaces.md`, *(CVSS n)* a finding in `CVSS.md`.

## The goal

A person replaces Linux, Windows or macOS with SlopOS and does not go back.
Two things decide that, and neither is the kernel's design: whether their
hardware works, and whether their programs run. Everything else is where
SlopOS can be better than all three:

- **A system that cannot be half updated.** Kernel, base and packages are
  replaced whole, tried first and rolled back.
- **One way for software.** One package form, one updater, any publisher.
- **An app gets what it was given.** Not every file the person can reach.
- **A trusted core small enough to check.**

## Order

| | Milestone | Over when |
|---|---|---|
| 1 | It does not fall over | A week of builds under memory pressure and random resets, no panic and no damaged root |
| 2 | A working day on SlopOS | The owner develops SlopOS on SlopOS for two weeks; Linux is touched only for what milestone 6 lists, a browser and the coding agent |
| 3 | Software arrives by itself | A second machine gets a kernel, a base, the toolchain and an app update with no host and no checkout |
| 4 | A laptop is a laptop | A day away from the desk: Wi-Fi, battery, lid, sound, a second screen |
| 5 | The programs people need | A browser that is used daily |
| 6 | No second computer | Tests, toolchain and install medium made on SlopOS |
| 7 | Somebody else's computer | A stranger installs it beside Windows, keeps it, and is safe |
| 8 | v1 | The promises in `self-hosting-on-hardware.md` turn on |

1 to 3 are in sequence. 4 and 5 are long and can start beside 3; 4 starts
with its ACPI and firmware rows, 5 with its event calls.

## 1. It does not fall over

Daily use loses a day's work to any of these.

| Work | Size | Why |
|------|------|-----|
| The per-CPU page cache's corruption found | M | *(KI, idle page zeroing)* CI panicked in `prezero_idle` on 10-18, 10-20 and 11-12, twice with a cache count past 64, all after the fix in `cb41e890`. The entry's severity is too low |
| The first-switch FPU save | S | A task switched out before its first restore saves another task's registers (`slopos-ostd/src/task/fpu_owner.rs`) |
| "Bulk slice copy corrupts" settled | S | `image/src/lib.rs` works around it with a byte loop. Fixed since, or a bug every program can meet |
| Limits that fit the machine | M | Fixed and never raisable: 4 GiB of address space, 256 descriptors and 256 MiB of outstanding disk blocks a process; 1024 open files, 128 `AF_UNIX` sockets, 64 memfds and 64 TCP connections (4 a shard) a machine |
| Clean mapped file pages are reclaimed | L | *(KI)* A large link dies and takes the filesystem read-only with it |
| A refused page or one bad read is `EIO`, not a read-only root | M | `DeviceError` counts as corruption, on reads too (`fs/src/ext4/mod.rs`) |
| Damage is recorded on disk, checked before the root mounts, and shown | M | The latch is in memory: the next boot mounts read-write over known damage |
| A missing input is a skip, not `ok` | S | `ci-suite` has no toolchain image and its rungs report `ok` with a reason, so self-hosting broke for six weeks unseen |
| A gate for what SlopOS's own tools lack | S | A script the guest's build runs may name only programs and options the base or the toolchain has. Seconds, and it would have caught `sort -z` and `od` |
| One recipe for the long checks, run by hand | S | `test-selfhost`, `test-install`, `test-installer`, a release kernel's boot: on the owner's machine, before a milestone ends and after a change to the toolchain, slibc or the build |
| A soak, run by hand | M | Parallel builds at the memory ceiling, random kills of QEMU, `e2fsck` after each: the three largest clusters of kernel fixes |
| The commit in every kernel, base and crash record; a crash shown after the reboot | S | Without it a report from the laptop names no source |

## 2. A working day on SlopOS

The development loop exists (`self-hosting-on-hardware.md`); this is what
makes a person stay in it. The laptop is on a cable and a second device holds
the browser. A coding agent runs on another machine, over `ssh` or through
`scripts/remote.py`, until milestone 5.

**Shell and terminal**

| Work | Size | Why |
|------|------|-----|
| `~`, `cd` to home, a startup file, `alias`, `local`, history on disk with search | M | `cd` goes to `/`; history is 64 lines in memory |
| Missing sequences: column and row addressing, `E` `F` `s` `u`, cursor shape, dim, italic; colon arguments and DCS swallowed; titles | M | `vt/src/lib.rs`; what every full-screen program sends |
| A `TERM` other systems know, terminfo, ncurses | M | `TERM=slopos` has no entry anywhere. bash with readline and vim or neovim follow |
| Symbols: ticks, braille, Powerline, one fallback font | M | Every build tool prints them |
| Tabs, search, font size, more than 1000 lines and 240 by 100 cells | M | A build log is lost |

**Desktop**

| Work | Size | Why |
|------|------|-----|
| Alt+Tab, close, new window, launch and half-screen keys | S | The compositor has one shortcut, Ctrl+Alt+Del |
| A window list per app in the dock; every minimised window reachable | S | The dock keeps an app's topmost window only |
| A window that maps itself takes no focus from typing | S | A background program receives the next keys |
| A launcher for every installed app; entries read when they change | M | The dock holds 16, read once at login |
| Files copies, moves, renames, deletes to a trash and opens with an app | M | It browses only |
| A screenshot | S | Bug reports |
| Two-finger click on the touchpad | S | Only button 1 is decoded |
| Integer scaling | M | The protocol's `scale` is always 1 |

**Tools**

| Work | Size | Why |
|------|------|-----|
| `chmod chown df du id awk dd sync lsblk`, xz, zstd | S | Absent from the base and the toolchain |
| Time from the network, time zones | M | No NTP, the RTC is never written, libc knows UTC alone |
| The resolver in the C library *(LI 2)*, retry over TCP | M | `/etc/hosts` is ignored, a truncated answer fails |
| Path-MTU: ICMP "fragmentation needed" lowers the segment size | S | Don't Fragment is set and the answer dropped |
| FAT and exFAT sticks, mounted and ejected by the person | L | The way files get on and off |
| `/proc` *(LI 3)*, then core dumps, `ptrace` and a debugger | L | A crashed program leaves one log line |
| Project search in the editor; rust-analyzer | M | The editor's language client can wait for neovim |
| `nice` does something, a shorter slice | S | It is stored and never read; peers alternate every 100 ms |
| TRIM and drive health | M | The disk now holds the only copy |
| The userland tests on the running kernel (`tests-without-a-host.md`) | L | The most frequent reason to go back to Linux |

## 3. Software arrives by itself

What Windows, Linux and macOS each get wrong, and the rule that avoids it:

| Theirs | Rule here |
|--------|-----------|
| Every app ships an updater | The system updates. An app has no way to, and needs none |
| A dozen package managers, each a distribution's copy | One form. The publisher builds and signs it; nobody repackages |
| One store decides, and takes its share | Any publisher, any address. The catalogue is a list, not a gate |
| An installer runs as administrator | No install step runs code. An image is shown or not |
| An uninstall leaves files | What a package keeps has one place, and removal names it |
| Downloaded or from the store, two behaviours | One. A package names the address its updates come from, signed by the same key |

So a person clicks a package on a web page, sees who made it and what it may
do, and from then on it updates with everything else. The catalogue holds the
same package. `cargo`, `npm` and `pip` stay what they are, a project's tools,
in the person's home.

What stands is the right base and stays: one verified image, swapped whole,
identity as name and signer, `libc.so` as the only binding, no shared writable
directory on a search path.

| Work | Size | Why |
|------|------|-----|
| The question names all a package does: services, ports, session programs, apps | S | `Grant` holds capabilities, actions, users and commands, and `within_key` checks capabilities: a trusted key's update can add an autostarted program unasked |
| An app's id belongs to its package | S | The first package by name claims any id, the base set's too |
| "Did not fit this boot" is not "turned off" | S | One failed activation sets `enabled = false` for good |
| SlopOS signs its packages, with one handover from nobody to the key | M | Before more machines exist: a key is another publisher to an unsigned name, and the way out deletes data |
| A key's successor, a revocation list, a short id | M | `installed-software.md`, Later |
| Releases: a version, a tag, an ISO, checksums, notes, an upgrade test from the last | M | There is none; also the medium to go back to |
| Signed kernel and base, held by `bootctl` | M | Moved ahead of v1: an update from the network needs it |
| The index: `pkgctl search`, `install <name>`, `update` | L | A signed list of sidecars with an address and a rising serial |
| Kernel, base and packages in one update, one place, on by default, tried and rolled back | L | The A/B half exists |
| The toolchain in parts: compiler, git and ssh, shell, build tools | M | One 950 MB image; a git fix replaces the compiler |
| Two versions of one package side by side | M | Toolchain pins |
| An install by a person who is no administrator, for a package that asks for nothing | M | `installed-software.md`, Later |
| Only the changed blocks downloaded | M | The hash tree already names them |
| Install window, a Software page, updates in Settings | M | Needs "open with" from milestone 2 |
| A range of window protocols, checked at install | M | An exact match today: one bump stops every app outside the base |
| `appkit` as a kit outside the tree: template, reference, a licence decision | L | GPL-3.0-or-later and linked statically, so no closed app can use it |
| How apps are confined, decided | M | Built in 7. Every package made before the decision is one that may break |

## 4. A laptop is a laptop

One machine has run SlopOS. Every other row here is easier to order once a
second, preferably AMD, does.

| Work | Size | Needs |
|------|------|-------|
| The laptop tested again on today's kernel, by a written list | S | Results end in October |
| Firmware files loaded from the root, and microcode | M | A rule for redistributable blobs in `NOTICE.md` |
| ACPI: a full interpreter, the embedded controller, events | L | The base of the next four rows |
| Battery, lid, power button, thermal | M | ACPI |
| Backlight, idle blanking and idle lock | M | |
| Deep idle, then suspend | XL | Every driver takes part, so its hooks come early |
| Wi-Fi: Intel AX200 to AX211 first, WPA2 and WPA3, its Settings page | XL | Firmware. OpenBSD's `iwx` is the reference with a licence that fits |
| Sound: HDA, a mixer, USB audio; the DSP path for built-in microphones | XL | An audio interface to choose |
| Intel mode setting: choice of mode, second screen, hotplug | XL | A compositor with more than one output |
| Bluetooth | L | Firmware |
| Desktop PCs: SATA, RTL8125 and Intel wired, more than 17 CPUs, a 32-bit HPET, firmware that hands over in x2APIC | L | Each is M or smaller and decides whether it boots, has a disk or a network |
| Media keys, webcam, SD, touchscreen | L | |

## 5. The programs people need

The route is source first: Linux's interfaces and a complete C library, so a
port is a recipe. Most rows of `linux-interfaces.md` serve the base; the calls
it leaves out serve programs, and go first.

| Work | Size | Opens |
|------|------|-------|
| `epoll`, `eventfd`, `timerfd`, `inotify` | M | Every event loop; async Rust unpatched |
| `mmap`: shared anonymous, private memfd, address hints, `mremap`; a real `madvise` | M | Python, JITs, allocators |
| The missing C library: `getline`, `regcomp`, `glob`, `openpty`, `pthread_cancel`, `sem_open`, `getrusage`, timers | M | Most command-line programs fail at the link |
| `statx`, `renameat2`, `fallocate`, `copy_file_range`, extended attributes | M | |
| A recipe builds a package, with a prefix of its own | M | Ports ship like apps |
| Python, make, perl; Go; Node or Bun | L | Tools, `gh`, a coding agent on the machine |
| evdev *(LI 5)* and DRM *(LI 6)* | L | SDL, foreign compositors |
| Wayland served by the compositor beside its own protocol | XL | GTK, Qt, browsers |
| Font shaping, fallback, emoji, input methods | XL | Most of the world's languages |
| A browser: Ladybird or Servo first | XL | Ladybird asks for POSIX, Unix sockets and Qt or a front end of our own |
| The GPU: memory, submission, Mesa | XL | From Alder Lake-P Intel's stack needs its GuC firmware |
| Notifications, drag and drop, rich clipboard, file picker, workspaces, fullscreen | L | One protocol version, after the range in 3 |
| PDF, media, mail, calendar, archives, a password store | L | Ports where one is good |
| Linux programs as they are, in a runtime package or a virtual machine | XL | See Decisions |

## 6. No second computer

| Work | Size | Plan |
|------|------|------|
| The kernel's tests on the machine | L | `tests-without-a-host.md` |
| Virtual machines: VT-x and AMD-V in the trusted core, a small monitor | XL | None. Runs the tests kernel in a window and Linux beside it |
| The compilers, recipes and install medium built on SlopOS | XL | `self-build.md` |
| sshd | M | None |

## 7. Somebody else's computer

| Work | Size |
|------|------|
| Confinement: an app reaches its own data; files, network, camera by being given them | XL |
| A question no app can imitate *(CVSS 0060)* | M |
| Disk encryption, unlocked at boot | L |
| Secure Boot: a signed loader | L |
| Real address randomisation, KPTI where the CPU needs it, Spectre and MDS, CET, IOMMU | XL |
| The open findings of `CVSS.md` closed | L |
| Fuzzing of what a stranger writes: ext4, USB, TCP, TLS, AML, images | M |
| An outside review of `tls-core`, or a reviewed library in its place | M |
| IPv6, a firewall, WireGuard, mDNS, captive portals | XL |
| NTFS read, SMB, backup and restore, snapshots | XL |
| Install beside Windows with its partition shrunk; a graphical repair | L |
| AMD and NVIDIA graphics | XL |
| Accessibility: screen reader, text size, high contrast; a light theme | XL |
| Translations | L |
| Printing | XL |
| Swap | L |

## 8. v1

`self-hosting-on-hardware.md` lists what turns on. Beside it: upgrades tested
across every published version, a base rolled back reading what the newer one
wrote, builds that come out the same twice, and a security review of all of
it.

## Beside every milestone

- CI takes no longer than it does. No integration or end-to-end run that is
  long joins it, on a push or on a schedule: those are recipes a person runs.
  A check earns a place in CI by taking seconds on inputs a job already has.
- The laptop runs each milestone's build, and what it hits goes into
  `KNOWN_ISSUES.md` the same day.
- A fix for a bug daily use found comes with the test that would have found
  it.
- The docs and README follow. Both are behind: the docs say *extension*, the
  README leaves out NVMe, USB and wired drivers and calls all of it `no_std`.
- `linux-interfaces.md` is taken as its phases are needed here: 2 and 3 in
  milestone 2, 5 and 6 in 5. Phases 4, 7 and 8 buy a person nothing on their
  own and wait.

## Decisions

Each has a default the roadmap assumes until the owner says otherwise.

| Question | Default | Instead |
|----------|---------|---------|
| Linux programs unmodified? | Ports from source first, a virtual machine later. It also runs the test kernel, and no Linux behaviour enters the base | Linux's binary interface in full, the road Asterinas is on with many more people |
| Foreign windows? | Wayland served beside our protocol | `appkit` alone, and every program written anew |
| Browser? | Ladybird or Servo when milestone 5 allows | Chromium or Firefox, each needing the sandbox, the GPU and most limits first |
| Closed apps on `appkit`? | An exception for linking, as the C library already allows | GPL apps only |
| Firmware blobs? | Shipped as a package, listed, never in the tree | None, and with that no Wi-Fi, no GPU and no Bluetooth |
| Which machines? | The one laptop, then one AMD desktop, then a published list | Everything at once |
