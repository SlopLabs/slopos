# Not yet in the docs

- **A read the device cannot answer fails its request, not the mount.** It is
  `EIO` to whoever asked (`Ext4Error::ReadFault`). What turns a mount
  read-only is a write or a flush the device refuses, a structure that fails
  its own check, a block past the device's end, or a verity mismatch. A
  journal block that cannot be read counts too: it may be the only copy.
- **A kill is never damage.** A write whose requester was killed stays owed
  and is written again: the block layer lands the first ahead of it or not at
  all. So a step that records a write as done does it after the write, and
  one that failed leaves "unknown", never "done" (the in-use stamp, the
  journal superblock). The one exception is closing a transaction written
  straight through, whose half-written end no retry can repair.
- A page fault whose read-around fails reads its own page alone before it
  gives up.
- **Damage is marked on the volume** (`s_state`'s error bit) as the mount turns
  read-only, and every later mount refuses writes until `e2fsck -fy` clears
  it. A mark a killed requester left unwritten is owed to the next operation;
  a mount that was read-only all along marks nothing.
- **A damaged root mends itself at startup** (`/bin/diskrepair`). Boot leaves the
  disk beside a root in memory, so nothing runs from it. Init runs `diskrepair
  startup` before anything is saved, crash records included: `e2fsck -p`, then a
  mount for writing, and only if that holds a restart onto the disk. A disk the
  next boot would refuse again must never restart the machine. What `-p` leaves
  is noted in `/run/disk-damaged`, and the desktop's disk panel offers
  `org.slopos.disk.repair` (`e2fsck -fy`), an administrator's to confirm.
- `/dev/root` links to the disk boot took for the root, mounted or not, unless
  it is protected against writes or holds what the kernel does not write. The
  action names no disk and works only on that one, while the note stands. A
  disk without SlopOS's owners record is never written unasked.
- **A repair writes beneath verity**, so a volume left read-only as damaged has
  its attested bitmap emptied on the medium as it is attached. A mount that
  trusts no attestation owes the medium that bitmap even if it writes nothing.
- A restart in a trial boot goes back to the default kernel, as any does.
- A marked volume's journal is still replayed, or files synced just before the
  damage would be missing; it stays read-only after.
- The desktop says so: a red disk in the menu bar and its panel, opened once,
  from `statfs` of `/` and `/mnt` (`chrome-core/src/disk.rs`). `root=auto` and
  `root=PARTUUID=` leave a disk that refuses writes at `/mnt` and run from
  memory, so what is saved then is lost.
- **A `write(2)` to a mapped file goes to the filesystem and to the page set
  both** (`filemap::write_file`), under the inode's stripe from the look to the
  copy. Only a mapping's stores live in a set alone.
- **A mapping holds its inode as a descriptor does** (`vfs::orphan`): an
  unlinked file's untouched pages can still be read, and `umount` of a
  filesystem with a live mapping is `EBUSY`. A lazy one writes the mapping's
  pages and ends its writeback. An idle set holds nothing, and whatever frees
  an inode forgets its set first.
- **A removal names its victim.** The VFS looks a name up, decides whether the
  inode is held, and `unlink_victim` / `rename_over` check under the
  filesystem's lock that the name still names it, or answer `Renamed` with
  nothing changed and the VFS looks again. Removals of one inode are counted
  (`vfs/orphan.rs`): it opens again only when the last has ended.
- **`VfsError::NoMemory` is `ENOMEM`**, no longer `EIO`: a shortage in ext4 is
  not a failed device.
- **A writeback cut short by a kill or a shortage stays queued**; only one the
  filesystem refused drops the pages.
- **Every change of length goes through `filemap::resize`**, and the set stays.
  Shrinking writes back what stays, truncates, then clears the pages past the
  end. Unlike Linux, a page a mapping already has there reads as zeros instead
  of raising `SIGBUS`.
- Pages to bring up: `architecture/filesystem` (the table under "When a disk
  mounts read-only"), `architecture/storage` ("Disks that come and go": a
  pulled stick turns read-only at its first failed write, not at a read).
