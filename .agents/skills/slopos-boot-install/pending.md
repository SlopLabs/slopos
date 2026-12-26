# Not yet in the docs

- **Every kernel and base names its commit.** `build_kernel.sh` and
  `build_initramfs.sh` take `SLOPOS_BUILD_TAG` from `scripts/build_tag.sh`:
  twelve digits, `-dirty` with uncommitted changes. Set but empty builds one
  that names nothing, which `just remote-install` needs to compare kernels.
- **A crash is news for one boot.** `bootctl collect` leaves `/run/last-crash`
  beside the record it saves, and the desktop shows it once a session.
- Pages: `architecture/boot`, `architecture/crash-recovery`.
