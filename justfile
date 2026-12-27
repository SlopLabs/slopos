set shell := ["bash", "-euo", "pipefail", "-c"]

rust_channel      := `sed -n 's/^channel[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' rust-toolchain.toml`
# The cargo a recipe builds with, chosen by the system it runs on. On Linux and
# macOS rustup's: `cargo` the owned sysroot (`+slopos`) SlopOS's targets build
# against, `host_cargo` the pinned nightly (`+<channel>`) the host's own tools
# build with, both made by `ensure_toolchain`. On SlopOS the installed cargo is
# both, and its check is the std stamp build_userland.sh holds it to.
cargo             := if os() == "slopos" { "cargo" } else { env("CARGO", "cargo") + " +slopos" }
host_cargo        := if os() == "slopos" { "cargo" } else { env("CARGO", "cargo") + " +" + rust_channel }
ensure_toolchain  := if os() == "slopos" { "true" } else { "scripts/ensure_toolchain.sh" }
rust_target       := "targets/x86_64-slos.json"
userland_target   := "targets/x86_64-unknown-slopos.json"
kernel_rustflags  := env("KERNEL_RUSTFLAGS", "-C force-frame-pointers=yes")
# The tree's checks (tools/xtask): source gates, kernel-ELF gates, the
# contract gates, the loose programs gate and clippy. Built by `host_cargo` for
# the system it runs on, into the shared target dir; a build recipe holds its
# output to them once built, on either system.
xtask             := host_cargo + " run --locked --release --quiet -p slopos-xtask --"

build_dir        := env("BUILD_DIR", "builddir")
cargo_target_dir := build_dir / "target"
limine_dir       := "third_party/limine"
ovmf_dir         := "third_party/ovmf"
fs_image_dir     := "fs/assets"
fs_image         := fs_image_dir / "ext4.img"
fs_image_tests   := fs_image_dir / "ext4-tests.img"
fs_image_persist := fs_image_dir / "ext4-persist.img"
# What the base's programs and assets (32M) and the apps' image (6M) need
# beside a 4M journal, with room to grow: a build that does not fit stops.
fs_image_size    := env("FS_IMAGE_SIZE", "64M")
# The tests image carries `bigprog_test`, a 24 MiB binary `exec` must map
# without staging it in kernel memory, and the C++ runtime with the two
# fixtures that exercise it. Sized on its own so the shipped root stays small.
# Kept tight: free blocks the suite writes stay in the block cache, and the 1G
# machine has no frames to spare by the time `sessions_test` forks its bomb.
# 6M of it holds the store's copy of the apps' image.
fs_image_size_tests := env("FS_IMAGE_SIZE_TESTS", "142M")
# Sized on its own: this disk holds work, not the shipped appliance root. What
# bounds it is the 4 bytes of resident verity hash per 4 KiB block the
# machine's RAM can hold, which the mount refuses past rather than discovering.
persist_image_size := env("PERSIST_IMAGE_SIZE", "512M")
# The capacity volume `just test-capacity` measures: 16 GiB, two orders of
# magnitude past the appliance root, which puts every mount-time allocation
# and every metadata cache decision past the size it was chosen at. It carries
# no verity trailer.
fs_image_capacity     := fs_image_dir / "ext4-capacity.img"
capacity_image_size   := env("CAPACITY_IMAGE_SIZE", "16G")
capacity_inode_ratio  := env("CAPACITY_INODE_RATIO", "16384")
capacity_qemu_mem     := env("CAPACITY_QEMU_MEM", "2G")
# The tree the volume is populated from, under build_dir so it is not tracked
# and so `git clean` reclaims it.
capacity_stage        := build_dir / "capacity-stage"

# The toolchain `just toolchain` built: the image a root offers, unless
# TOOLCHAIN_STAGE names another image's directory, and the tree it packs. A root
# without one builds all the same.
toolchain_image       := env("TOOLCHAIN_STAGE", build_dir / "slopos-toolchain/image")
toolchain_install     := build_dir / "slopos-toolchain/install"
essentials_image      := build_dir / "slopos-essentials"
# slopos_package_core::OFFERED; each image is a host tree of its own.
offered               := "/var/lib/slopos/offered"
essentials_offered    := essentials_image + ":" + offered + ":slopos-essentials"
toolchain_offered     := toolchain_image + ":" + offered + ":slopos-toolchain"
# Free space a root keeps for a checkout's builds: a clean dev and tests system
# build, kernels, userlands, bases and the C++ runtime, holds 4.8G of it, and
# `just precommit` over them (the host crates' tests, clippy's three targets)
# 11.8G. A root with less is grown.
root_free_floor       := env("ROOT_FREE_FLOOR", "16G")
# The log both roots carry: sized for the volume the floor grows a root into,
# not the size it starts at.
root_journal_size     := "64M"
# The self-hosting root the toolchain, self-hosting and guest-install checks
# boot: the persistent root's shape and a clone seeded with the vendored crates,
# under the tests base. Rebuilt every run, as the tests image is.
fs_image_selfhost     := fs_image_dir / "ext4-selfhost.img"
selfhost_stage        := build_dir / "selfhost-stage"
# The host's half of the ladder's ssh fixture, which `sshd -i` serves the
# guest from; staged with the root, so both boots of `test-toolchain` use it.
ladder_sshd           := build_dir / "ladder-sshd"
# Outside the root, so `just reset root` keeps what the guest pushed.
guest_push_repo       := fs_image_dir / "guest-push.git"
# A compiler session: the `core` compile peaks at 1.15 GiB anonymous, and the
# file map's per-process cap is usable memory / 8, which the debug tests
# kernel's link exceeds at 4G (126394 pages against 124720).
dev_qemu_mem          := env("DEV_QEMU_MEM", "6G")
# The toolchain's execs and forks hold interrupts masked for seconds under TCG,
# which runs that work far slower than the timer; at the default threshold each
# is an NMI report on the serial console of an hours-long build.
dev_watchdog          := "watchdog.miss_threshold=300"
initramfs        := build_dir / "initramfs.cpio"
initramfs_tests  := build_dir / "initramfs-tests.cpio"

# The installer's medium beside the kernel and base: Limine for the ESP, and
# with PAYLOAD=1 the toolchain's image and a clone of HEAD for /src.
payload      := env("PAYLOAD", "0")
payload_on   := if payload =~ '^(1|true|on|yes)$' { "1" } else { "0" }

# One artifact per variant: a shared path lets whichever build ran last answer
# for all three — to the gates, to gdb, to the ISO. An ISO with the payload
# installs a system that builds itself, ten times slower on a dev kernel.
kernel_release   := env("KERNEL_RELEASE", payload_on)
kernel_variant   := if kernel_release == "1" { "release" } else { "dev" }
kernel_variant_tests := if kernel_release == "1" { "release-tests" } else { "tests" }
kernel_elf       := build_dir / ("kernel-" + kernel_variant + ".elf")
kernel_elf_tests := build_dir / ("kernel-" + kernel_variant_tests + ".elf")
kernel_features_tests := "slopos-testing/qemu-exit kernel/tests"

# The QEMU monitor and GDB stub of a `boot-debug` run. Unix sockets in the
# build directory: whoever connects reads and writes the guest's memory.
monitor_sock := build_dir / "qemu-monitor.sock"
gdb_sock     := build_dir / "qemu-gdb.sock"

iso          := build_dir / "slop.iso"
install_medium := build_dir / "install.cpio"
# `test-installer`'s medium: the optimized tests system, always with the payload
# unless INSTALLER_PAYLOAD=0, whose install then clones a slot rather than
# building one.
iso_installer   := build_dir / "slop-installer.iso"
installer_medium := build_dir / "install-tests.cpio"
installer_live_cmdline := "tests=on tests.shutdown=on tests.verbosity=summary boot.debug=off roulette=skip root=initramfs " + dev_watchdog + " tests.run=*installer*"
iso_tests    := build_dir / "slop-tests.iso"
# `test-elf`: a kernel built elsewhere, never the build's own ISO.
iso_elf_tests := build_dir / "slop-elf-tests.iso"
iso_usb := build_dir / "slop-usb.iso"
log_file     := env("LOG_FILE", "test_output.log")

# The UEFI boot disk, in the layout every SlopOS disk has: an ESP with Limine,
# a boot partition with A/B kernel slots, and a crash partition.
boot_disk    := build_dir / "boot-disk.img"

ports        := ""
net_env      := if ports != "" { "NET=1 NET_PORTS=" + ports } else { "" }

qemu_bin     := env("QEMU_BIN", "qemu-system-x86_64")
qemu_smp     := env("QEMU_SMP", "4")
qemu_mem     := env("QEMU_MEM", "512M")
qemu_accel   := if os() == "macos" { env("QEMU_ACCEL", "hvf:tcg") } else { env("QEMU_ACCEL", "kvm:tcg") }
qemu_display := if os() == "macos" { env("QEMU_DISPLAY", "cocoa") } else { env("QEMU_DISPLAY", "auto") }
qemu_cpu     := env("QEMU_CPU", "host")

qemu_fb_width       := env("QEMU_FB_WIDTH", "1920")
qemu_fb_height      := env("QEMU_FB_HEIGHT", "1080")
qemu_fb_auto        := env("QEMU_FB_AUTO", "1")
qemu_fb_auto_policy := env("QEMU_FB_AUTO_POLICY", "primary")
qemu_fb_auto_output := env("QEMU_FB_AUTO_OUTPUT", "")
qemu_gtk_zoom       := env("QEMU_GTK_ZOOM_TO_FIT", "off")
# Emulated display adapter: virtio-vga (default), virtio-gpu-pci, or vga.
gpu                 := env("GPU", "virtio-vga")

boot_log_timeout := env("BOOT_LOG_TIMEOUT", "15")
boot_cmdline     := env("BOOT_CMDLINE", "tests=off root=initramfs")
test_cmdline     := "tests=on tests.shutdown=on tests.verbosity=summary boot.debug=on roulette=skip root=auto mount=LABEL=slopos-media:/media"
# `builddir/run_tests` reads `test_cmdline` (`just --evaluate`) and threads its
# filter / verbosity flags into the ISO through `TEST_CMDLINE=…`.
test_cmdline_effective := env("TEST_CMDLINE", test_cmdline)
# The self-hosting root's boots run a compiler: debug klog there is a line per
# thread created and exited, over a serial port that costs a VM exit a byte.
dev_test_cmdline   := replace(test_cmdline, "boot.debug=on", "boot.debug=off")
# Appended to the self-hosting root's boots, e.g. `prof=on`.
test_cmdline_extra := env("TEST_CMDLINE_EXTRA", "")

debug         := env("DEBUG", "0")
debug_flag    := if debug =~ '^(1|true|on|yes)$' { "boot.debug=on" } else { "" }
roulette      := env("ROULETTE", "1")
roulette_flag := if roulette =~ '^(0|false|off|no|skip)$' { "roulette=skip" } else { "" }
boot_cmdline_effective := trim(replace(boot_cmdline + " " + debug_flag + " " + roulette_flag, "  ", " "))
dev_boot_cmdline := trim(replace("tests=off " + debug_flag + " " + roulette_flag, "  ", " "))

userland_bins       := `. scripts/lib/base.sh && printf %s "$BASE_PROGRAMS"`
coreutils_tools     := `. scripts/lib/base.sh && printf %s "$COREUTILS_TOOLS"`
test_userland_bins  := `. scripts/lib/base.sh && printf %s "$BASE_TEST_PROGRAMS"`
test_shared_objects := `. scripts/lib/base.sh && printf %s "$BASE_TEST_SHARED_OBJECTS"`
base_recipe_programs := `. scripts/lib/base.sh && printf %s "$BASE_RECIPE_PROGRAMS"`
base_recipes        := `. scripts/lib/base.sh && printf %s "$BASE_RECIPES"`
recipes_prefix      := if os() == "slopos" { "/opt/slopos-toolchain" } else { build_dir / "slopos-recipes/prefix" }
base_recipe_env     := "RECIPE_PROGRAM_DIR=" + recipes_prefix / "libexec" + " RECIPE_PROGRAMS=\"" + base_recipe_programs + "\" RECIPE_LICENSE_DIR=" + recipes_prefix / "share/licenses" + " RECIPE_LICENSES=\"" + base_recipes + "\""
# A machine the host drives through remoted stays paired: on SlopOS the base it
# builds carries the pairing the running base does.
base_pairing        := if os() == "slopos" { if path_exists("/usr/share/slopos/remote/remote.conf") == "true" { "/usr/share/slopos/remote" } else { "" } } else { "" }

[doc("Install the pinned Rust toolchain, materialize the owned `slopos` sysroot, verify the workspace and report the host tools the recipes still lack; on SlopOS, hold the toolchain image to the one this tree needs")]
setup: (_need "setup")
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "{{os()}}" = slopos ]; then
        . scripts/lib/toolchain_pin.sh
        . scripts/lib/toolchain_identity.sh
        sysroot="$(rustc --print sysroot)"
        why="$(tp_hold_toolchain . "$sysroot" 2>&1)" || { echo "just setup: $why" >&2; exit 1; }
        echo "just setup: the toolchain at $sysroot is $(tp_toolchain_identity .), the one this tree needs"
    else
        scripts/ensure_toolchain.sh
        if scripts/host_tools.sh has go; then
            scripts/ensure_go.sh
        fi
        mkdir -p {{build_dir}}
        CARGO_TARGET_DIR={{cargo_target_dir}} {{host_cargo}} metadata --locked --format-version 1 >/dev/null
    fi
    scripts/host_tools.sh doctor

# Where a recipe runs. A build or a gate runs on both systems. One that
# emulates a machine, or needs the host's image or cross-build tools, depends
# on `_host` first; one that installs into the machine it runs on, on
# `_slopos`. Either refuses in one line before anything is built.
[no-exit-message]
_host recipe:
    @[ "{{os()}}" != slopos ] || { echo "just {{recipe}}: runs on a Linux or macOS host; SlopOS builds with just build and puts a build to use with just install and just install-kernel" >&2; exit 1; }

[no-exit-message]
_slopos recipe:
    @[ "{{os()}}" = slopos ] || { echo "just {{recipe}}: installs into the SlopOS machine it runs on; from this host, just remote-install installs on a paired one" >&2; exit 1; }

# Listed before a recipe's other dependencies, so a missing tool is reported
# before anything is built. scripts/host_tools.txt names each recipe's tools.
[no-exit-message]
_need recipe:
    @scripts/host_tools.sh need {{recipe}}

[doc("Report the host tools the recipes run: which are missing, the command that installs them on this system, and the recipes each one blocks")]
doctor:
    @scripts/host_tools.sh doctor

# A userland build, the same on both systems: the base's programs, libc.so and
# the apps, and with `--test` the suite's programs and the C++ runtime. On the
# host `cargo` is the owned sysroot, whose pinned std and libc forks
# `-Zbuild-std` resolves this target's std from.
_userland mode:
    {{ensure_toolchain}}
    CARGO="{{cargo}}" USERLAND_TARGET={{userland_target}} \
        scripts/build_userland.sh "{{build_dir}}" "{{cargo_target_dir}}" {{mode}}

# Holds the apps' programs to the programs gate as it packs them. A root is
# offered the whole directory, so nothing but this image and its sidecar stays.
_build-userland: (_userland "")
    CARGO="{{host_cargo}}" CARGO_TARGET_DIR={{cargo_target_dir}} \
        scripts/build_package.sh {{build_dir}}/apps {{essentials_image}} {{build_dir}}/libc.so
    find {{essentials_image}} -mindepth 1 ! -name slopos-essentials.pkg ! -name 'slopos-essentials.meta*' -delete

# The programs the packages of `package_test`, `package_action_test` and
# `package_service_test` carry are held to the gate here.
_build-userland-tests: _build-userland (_userland "--test")
    {{xtask}} programs {{build_dir}}/libc_probe.elf {{build_dir}}/pkg_daemon.elf

# `VERITY=off` for the tests image because the suite writes to it; the
# shipped image keeps its trailer and `test_verity_artifact_*` mounts it.
# `PRESERVE_FS_IMAGE=0` on the tests image is load-bearing: a persistent `/`
# makes every filesystem test a mutation of the image the next run boots
# from, so CI is order-independent only if each run starts from a fresh one.
_fs-image: (_host "_fs-image") _build-userland
    FS_IMAGE_SIZE={{fs_image_size}} VERITY=on PRESERVE_FS_IMAGE=0 COREUTILS_LINKS="{{coreutils_tools}}" \
        FS_HOST_TREES="{{essentials_offered}}" \
        scripts/build_fs_image.sh "{{fs_image}}" "{{build_dir}}" {{userland_bins}}

_fs-image-tests: (_host "_fs-image-tests") _build-userland-tests
    FS_IMAGE_SIZE={{fs_image_size_tests}} VERITY=off PRESERVE_FS_IMAGE=0 COREUTILS_LINKS="{{coreutils_tools}}" \
        EXTRA_SHARED_OBJECTS="{{test_shared_objects}}" FS_HOST_TREES="{{essentials_offered}}" \
        scripts/build_fs_image.sh "{{fs_image_tests}}" "{{build_dir}}" {{test_userland_bins}}

# A root is offered the toolchain's directory whole, so one that holds no
# image would offer what installs nothing.
[no-exit-message]
_toolchain-image:
    @[ ! -d "{{toolchain_image}}" ] || [ -f "{{toolchain_image}}/slopos-toolchain.pkg" ] || { echo "{{toolchain_image}} holds no slopos-toolchain.pkg: run just toolchain, or remove it for a root without a toolchain" >&2; exit 1; }

# `VERITY=rw`: writable, and attested wherever no boot rewrote a block. The
# system is the booted base, mounted over the root's base directories; the
# images it offers are the host's, replaced when they change; the clone at
# /src/slopos is the guest's once seeded, so it is staged only for a root
# without one.
_fs-image-persist: (_host "_fs-image-persist") _toolchain-image _build-userland
    #!/usr/bin/env bash
    set -euo pipefail
    seed=""
    if [ ! -f "{{fs_image_persist}}" ] || ! python3 scripts/fs_tree.py exists "{{fs_image_persist}}" /src; then
        scripts/stage_workspace.sh "{{build_dir}}/workspace"
        seed="{{build_dir}}/workspace:/src"
    fi
    FS_IMAGE_SIZE={{persist_image_size}} FS_JOURNAL_SIZE={{root_journal_size}} VERITY=rw PRESERVE_FS_IMAGE=1 FS_BASE=boot \
        FS_HOST_TREES="{{toolchain_offered}} {{essentials_offered}}" FS_SEED_TREES="$seed" FS_FREE_FLOOR={{root_free_floor}} \
        scripts/build_fs_image.sh "{{fs_image_persist}}" "{{build_dir}}"
    rm -rf "{{build_dir}}/workspace"

# The persistent root's shape, with the clone seeded `--vendored`, so a build
# in the guest reads no network, and the fixtures the toolchain ladder fetches
# from. The tests base comes from the boot module; init installs the images it
# offers.
_fs-image-selfhost: (_host "_fs-image-selfhost") _toolchain-image _build-userland
    #!/usr/bin/env bash
    set -euo pipefail
    rm -rf "{{selfhost_stage}}"
    scripts/stage_workspace.sh "{{selfhost_stage}}/src" --vendored
    scripts/stage_ladder_fixtures.sh "{{selfhost_stage}}/ladder" "{{ladder_sshd}}"
    FS_IMAGE_SIZE=1G FS_JOURNAL_SIZE={{root_journal_size}} VERITY=rw PRESERVE_FS_IMAGE=0 FS_BASE=boot \
        FS_HOST_TREES="{{toolchain_offered}} {{essentials_offered}} {{selfhost_stage}}/ladder:/home/user/ladder" \
        FS_SEED_TREES="{{selfhost_stage}}/src:/src" FS_FREE_FLOOR={{root_free_floor}} \
        scripts/build_fs_image.sh "{{fs_image_selfhost}}" "{{build_dir}}"
    rm -rf "{{selfhost_stage}}"

# The capacity volume: a filesystem two orders of magnitude past the appliance
# root, which is the medium `just test-capacity` measures a mount, a search, a
# write and a tree walk against. Preserved and opt-in — an mkfs of this size
# writes ~256 MiB of inode tables, so building it on every run would dominate
# the suite.
#
# It comes up holding residency, not geometry alone: a checked-out copy of this
# repository plus the pinned toolchain sysroot.
_fs-image-capacity: (_host "_fs-image-capacity")
    #!/usr/bin/env bash
    set -euo pipefail
    populate=""
    # Staged only for a fresh mkfs: with the image already there the build
    # below preserves it and never repopulates, so staging would copy a
    # gigabyte for nothing.
    if [ ! -f "{{fs_image_capacity}}" ]; then
        # Checked before any staging work: the repository alone is ~1500 files
        # and 17 MB, which the kernel's walk budgets accept and
        # `min-files`/`min-treebytes` in scripts/gates/fsperf/tests.txt do not.
        # An image built without the sysroot passes the test and fails the gate,
        # so the floor only describes a tree this recipe can actually build if a
        # missing sysroot stops it here.
        sysroot="${RUSTUP_HOME:-$HOME/.rustup}/toolchains/{{rust_channel}}-x86_64-unknown-linux-gnu"
        if [ ! -d "$sysroot" ]; then
            echo "capacity: no toolchain sysroot at $sysroot" >&2
            echo "  The capacity volume holds this repository plus the {{rust_channel}}" >&2
            echo "  sysroot, and the residency floors the gate grades are measured off" >&2
            echo "  both halves. Install it with: scripts/ensure_toolchain.sh" >&2
            echo "  (or set RUSTUP_HOME to the rustup that already has it)." >&2
            exit 1
        fi
        rm -rf "{{capacity_stage}}"
        mkdir -p "{{capacity_stage}}/repo" "{{capacity_stage}}/sysroot"
        # `git archive`, not a copy of the worktree: exactly what is committed,
        # with no builddir/ and no tens of GB of cargo output.
        git archive HEAD | tar -x -C "{{capacity_stage}}/repo"
        cp -a "$sysroot/." "{{capacity_stage}}/sysroot/"
        populate="{{capacity_stage}}"
    fi
    FS_IMAGE_SIZE={{capacity_image_size}} FS_INODE_RATIO={{capacity_inode_ratio}} FS_LABEL=slopos-capacity \
        VERITY=off PRESERVE_FS_IMAGE=1 FS_POPULATE_DIR="$populate" \
        scripts/build_fs_image.sh "{{fs_image_capacity}}" "{{build_dir}}"

[doc("Discard the persistent root so the next just boot builds it fresh, with a new clone of HEAD at /src/slopos: what the guest wrote and has not pushed goes with it")]
reset DISK: (_host "reset")
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{DISK}}" in
        root) img="{{fs_image_persist}}" ;;
        *) echo "usage: just reset root" >&2; exit 2 ;;
    esac
    rm -rf "$img" "$img.stamp" "$img.host"
    echo "reset: discarded $img; the next just boot builds a fresh one"

# Parsed here: after the recipe name, just passes `NAME=value` through as a
# literal argument rather than setting anything.
[positional-arguments]
[doc("Copy one file off the persistent root, or IMAGE, once the guest has shut down: just export-file PATH=/src/slopos/builddir/kernel-release.elf OUT=builddir/guest.elf")]
export-file +ARGS: (_host "export-file")
    #!/usr/bin/env bash
    set -euo pipefail
    file="" out="" image="{{fs_image_persist}}"
    for arg in "$@"; do
        case "$arg" in
            PATH=*) file="${arg#PATH=}" ;;
            OUT=*) out="${arg#OUT=}" ;;
            IMAGE=*) image="${arg#IMAGE=}" ;;
            *) file="" out=""; break ;;
        esac
    done
    if [ -z "$file" ] || [ -z "$out" ]; then
        echo "usage: just export-file PATH=<path on the image> OUT=<host path> [IMAGE=<image>]" >&2
        exit 2
    fi
    scripts/export_fs_file.sh "$file" "$image" "$out"

# The recipes whose programs every base carries: cross-built on the host, where
# their build needs the tests userland's libraries; on SlopOS the toolchain
# image carries them.
_base-recipes: _build-userland (_userland if os() == "slopos" { "" } else { "--test" })
    {{ if os() == "slopos" { "" } else { "BUILD_DIR=" + build_dir + " scripts/build_recipes.sh " + base_recipes } }}

_initramfs: _build-userland _base-recipes
    COREUTILS_LINKS="{{coreutils_tools}}" {{base_recipe_env}} REMOTE_PAIRING_DIR="{{base_pairing}}" \
        scripts/build_initramfs.sh "{{initramfs}}" "{{build_dir}}" {{userland_bins}}

_initramfs-tests: _build-userland-tests _base-recipes
    COREUTILS_LINKS="{{coreutils_tools}}" EXTRA_SHARED_OBJECTS="{{test_shared_objects}}" {{base_recipe_env}} \
    REMOTE_PAIRING_DIR="{{base_pairing}}" \
        scripts/build_initramfs.sh "{{initramfs_tests}}" "{{build_dir}}" {{test_userland_bins}}

# A variant is a kernel and the base it boots with: release and dev the shipped
# base, tests and release-tests a kernel carrying the suite and the base its
# programs.
_variant-kernel variant: (_kernel variant if variant =~ '^(release|dev)$' { "" } else if variant =~ '^(release-)?tests$' { kernel_features_tests } else { error("the variants are release, dev, tests and release-tests, not " + variant) })

_variant-base variant:
    just {{ if variant =~ '^(release|dev)$' { "_initramfs" } else if variant =~ '^(release-)?tests$' { "_initramfs-tests" } else { error("the variants are release, dev, tests and release-tests, not " + variant) } }}

[doc("Build the package laid out in DIR (bin/, libexec/, lib/, share/ and .package/{release,declare}) into builddir/packages/<name>.pkg and its sidecar <name>.meta, checked as pkgctl checks an install against this build's libc.so. PACKAGE_KEY names an SSH Ed25519 key to sign the sidecar with, for `pkgctl install-signed`; `scripts/remote.py install --package` installs it on a paired machine")]
package DIR: (_need "package") _build-userland
    scripts/build_package.sh "{{DIR}}" "{{build_dir}}/packages" "{{build_dir}}/libc.so"

# A kernel build around scripts/build_kernel.sh, the same on both systems: the
# toolchain before, the ELF gates after. On the host `cargo` is the owned
# sysroot inside the checkout, so std's sources sit at the same
# workspace-relative path there and on SlopOS.
_kernel variant features='':
    {{ensure_toolchain}}
    CARGO="{{cargo}}" RUST_TARGET={{rust_target}} KERNEL_RUSTFLAGS="{{kernel_rustflags}}" \
    KERNEL_RELEASE={{ if variant =~ '^release' { "1" } else { "0" } }} \
        scripts/build_kernel.sh "{{build_dir}}" "{{cargo_target_dir}}" "{{features}}"
    {{xtask}} elf --variant {{variant}} "{{build_dir}}/kernel-{{variant}}.elf"
    {{xtask}} lint kernel-pml4-writer

[doc("Build a system: the kernel, builddir/kernel-<VARIANT>.elf, and the base it boots with, builddir/initramfs.cpio, or builddir/initramfs-tests.cpio for a tests variant, whose kernel carries the suite and whose base the suite's programs. VARIANT is release, dev, tests or release-tests; KERNEL_RELEASE=1 makes release the default, dev otherwise")]
build VARIANT=kernel_variant: (_need "build") (_variant-kernel VARIANT) (_variant-base VARIANT)

# No base: building the userland binaries is most of the wall
# clock, and a gate-only job has no use for them.
[doc("Build the kernel ELF alone, skipping the userland and the base — for gate-only jobs")]
build-kernel-only: (_need "build-kernel-only") (_kernel kernel_variant)

[doc("On SlopOS, try a build: build the kernel, the userland, the base and the apps for VARIANT (release, dev or tests), hold the build to the base interface and libc.so's growth, and hand the base and the kernel to bootctl base try, which runs the base at once when the running kernel serves it, writing nothing, and otherwise writes it for the next boot and puts the kernel into the spare slot, armed to boot once; it prints the command that keeps the trial. The apps' image goes in with pkgctl once the running libc.so is the one they were built against; otherwise the command that installs it is printed")]
install VARIANT="release": (_slopos "install") (_need "install") (_variant-kernel VARIANT) (_variant-base VARIANT) base-interface libc-exports
    #!/usr/bin/env bash
    set -euo pipefail
    bootctl base try "$PWD/{{build_dir}}/{{ if VARIANT =~ 'tests$' { "initramfs-tests.cpio" } else { "initramfs.cpio" } }}" \
        --kernel "$PWD/{{build_dir}}/kernel-{{VARIANT}}.elf"
    apps="/bin/pkgctl install $PWD/{{essentials_image}}/slopos-essentials.pkg"
    if cmp -s /lib/libc.so "{{build_dir}}/libc.so"; then
        $apps || echo "install: the apps stay as they were"
    else
        echo "install: the apps need this build's libc.so; once its base runs, run in $PWD: $apps"
    fi

[doc("On SlopOS, try a build's kernel: build the VARIANT kernel (release, dev, tests or release-tests), hold the tree to the base interface, and put the kernel into the boot slot that is not the default, arming one boot of it, which bootctl reboot tries and bootctl commit keeps")]
install-kernel VARIANT="release": (_slopos "install-kernel") (_need "install-kernel") (_variant-kernel VARIANT) base-interface
    #!/usr/bin/env bash
    set -euo pipefail
    slot="$(bootctl spare)"
    bootctl install "$slot" "$PWD/{{build_dir}}/kernel-{{VARIANT}}.elf"
    bootctl oneshot "slopos-$slot"
    echo "install-kernel: bootctl reboot tries slopos-$slot once; bootctl commit there keeps it"

_install-medium: (_host "_install-medium") _build-userland
    #!/usr/bin/env bash
    set -euo pipefail
    toolchain=""
    if [ "{{payload_on}}" = 1 ]; then
        toolchain="{{toolchain_image}}"
    fi
    LIMINE_DIR={{limine_dir}} ESSENTIALS={{essentials_image}} scripts/build_install_medium.sh "{{install_medium}}" ${toolchain:+"$toolchain"}

[doc("Build the live ISO (builddir/slop.iso): kernel + initramfs, runs from RAM with no disk, and installs from it with /bin/installer. PAYLOAD=1 builds the release kernel and adds the toolchain image and a clone of HEAD in a partition the kernel mounts from the stick, which the installer offers to the new root and copies to /src; booted as a CD, as boot-live attaches it, the kernel reads no payload. REMOTE=1 packs the base paired with this host's broker (builddir/initramfs-remote.cpio), so the live system and every system installed from it dial `just remote-serve`; that ISO carries the broker's token and is for your own machines. Honors BOOT_CMDLINE")]
iso: (_host "iso") (_need "iso") _initramfs _install-medium (_kernel kernel_variant)
    #!/usr/bin/env bash
    set -euo pipefail
    base="{{initramfs}}"
    if [[ "${REMOTE:-0}" =~ ^(1|true|on|yes)$ ]]; then
        just _initramfs-remote
        base="{{initramfs_remote}}"
    fi
    KERNEL_ELF={{kernel_elf}} LIMINE_DIR={{limine_dir}} INITRAMFS_FILE="$base" INSTALL_ARCHIVE={{install_medium}} \
    QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
    QEMU_FB_AUTO={{qemu_fb_auto}} QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
    QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
        scripts/build_iso.sh "{{iso}}" "{{build_dir}}" "{{boot_cmdline_effective}}"

# The live system `test-installer` boots: the tests system, so installer_test
# runs, and the medium with the payload unless INSTALLER_PAYLOAD=0.
_iso-installer: (_host "_iso-installer") _initramfs-tests (_kernel kernel_variant_tests kernel_features_tests)
    #!/usr/bin/env bash
    set -euo pipefail
    toolchain=""
    if [[ ! "${INSTALLER_PAYLOAD:-1}" =~ ^(0|false|off|no)$ ]]; then
        toolchain="{{toolchain_image}}"
    fi
    LIMINE_DIR={{limine_dir}} ESSENTIALS={{essentials_image}} scripts/build_install_medium.sh "{{installer_medium}}" ${toolchain:+"$toolchain"}
    KERNEL_ELF={{kernel_elf_tests}} LIMINE_DIR={{limine_dir}} INITRAMFS_FILE={{initramfs_tests}} \
    INSTALL_ARCHIVE={{installer_medium}} QEMU_FB_AUTO=0 \
        scripts/build_iso.sh "{{iso_installer}}" "{{build_dir}}" "{{installer_live_cmdline}}"

# `_fs-image`: the harness attaches the shipped image as a snapshot disk.
_iso-tests: (_host "_iso-tests") _fs-image _fs-image-tests _initramfs-tests (_kernel kernel_variant_tests kernel_features_tests)
    KERNEL_ELF={{kernel_elf_tests}} LIMINE_DIR={{limine_dir}} INITRAMFS_FILE={{initramfs_tests}} \
    QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
    QEMU_FB_AUTO={{qemu_fb_auto}} QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
    QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
        scripts/build_iso.sh "{{iso_tests}}" "{{build_dir}}" "{{test_cmdline_effective}}"

# `tests.run=__userland_only__` is a glob that deliberately matches no kernel
# test, leaving the userland phase as the only thing exercised.
_iso-tests-userland-only: (_host "_iso-tests-userland-only") _fs-image-tests _initramfs-tests (_kernel kernel_variant_tests kernel_features_tests)
    KERNEL_ELF={{kernel_elf_tests}} LIMINE_DIR={{limine_dir}} INITRAMFS_FILE={{initramfs_tests}} \
    QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
    QEMU_FB_AUTO={{qemu_fb_auto}} QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
    QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
        scripts/build_iso.sh "{{iso_tests}}" "{{build_dir}}" \
            "{{test_cmdline_effective}} tests.run=__userland_only__"

# Rebuilt from scratch every run: both slots hold this build and slot a is the default.
_boot-disk: (_host "_boot-disk") _fs-image-tests _initramfs-tests (_kernel kernel_variant_tests kernel_features_tests)
    LIMINE_DIR={{limine_dir}} \
    QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
    QEMU_FB_AUTO={{qemu_fb_auto}} QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
    QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
        scripts/build_bootdisk.sh "{{boot_disk}}" "{{kernel_elf_tests}}" "{{initramfs_tests}}" "{{test_cmdline_effective}}"

_boot-disk-dev: (_host "_boot-disk-dev") _initramfs (_kernel kernel_variant)
    LIMINE_DIR={{limine_dir}} \
    QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
    QEMU_FB_AUTO={{qemu_fb_auto}} QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
    QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
        scripts/build_bootdisk.sh "{{boot_disk}}" "{{kernel_elf}}" "{{initramfs}}" "{{dev_boot_cmdline}}"

_qemu-boot mode video iso fs_image *extra_env:
    QEMU_BIN={{qemu_bin}} QEMU_SMP={{qemu_smp}} QEMU_MEM={{qemu_mem}} \
    QEMU_ACCEL={{qemu_accel}} QEMU_CPU={{qemu_cpu}} QEMU_DISPLAY={{qemu_display}} \
    VIDEO={{video}} \
    QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
    QEMU_FB_AUTO={{qemu_fb_auto}} QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
    QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
    QEMU_GTK_ZOOM_TO_FIT={{qemu_gtk_zoom}} \
    GPU={{gpu}} \
    OVMF_DIR={{ovmf_dir}} \
    {{extra_env}} \
        scripts/qemu_run.sh "{{mode}}" "{{iso}}" "{{fs_image}}"

# Optimized by default: a dev-profile kernel spends ten times as long in every
# syscall and page fault a compiler makes. A disk closed mid-write boots
# unrefreshed, because the host cannot write into an image whose journal the
# kernel has yet to replay.
[doc("Boot the development machine and spin the Wheel of Fate: a persistent / carrying the toolchain and a clone of HEAD, and an A/B boot disk the guest installs into. KERNEL_RELEASE=0 for a dev kernel, VIDEO=0 for serial only, ports=7777,8080 to forward")]
boot: (_host "boot") (_need "boot")
    #!/usr/bin/env bash
    set -euo pipefail
    export KERNEL_RELEASE="${KERNEL_RELEASE:-1}"
    refresh=_fs-image-persist
    . scripts/lib/ext4.sh
    if [ -f "{{fs_image_persist}}" ] && ext4_has_feature "{{fs_image_persist}}" has_journal &&
       [ -n "$(ext4_unrest "{{fs_image_persist}}")" ]; then
        echo "boot: {{fs_image_persist}} was closed mid-write; booting it unrefreshed so its journal replays" >&2
        refresh=""
    fi
    just _boot-disk-dev $refresh
    echo "boot: in the guest: cd /src/slopos; git pull; just install; for a kernel, just install-kernel; bootctl reboot"
    echo "boot: the guest's git push lands in {{guest_push_repo}}; git fetch {{guest_push_repo}} <branch> takes it"
    QEMU_MEM="${QEMU_MEM:-{{dev_qemu_mem}}}" GIT_PUSH_REPO="$PWD/{{guest_push_repo}}" \
        just _qemu-boot "interactive" "${VIDEO:-1}" {{boot_disk}} {{fs_image_persist}} BOOT_DISK_IMG={{boot_disk}} {{net_env}}

[doc("just boot without the Wheel of Fate")]
boot-fast: (_host "boot-fast") (_need "boot-fast")
    ROULETTE=0 just boot

[doc("just boot-fast on the dev kernel with QEMU's GDB stub and monitor on Unix sockets in the build directory; attach with debug-gdb, debug-bt or debug-monitor")]
boot-debug: (_host "boot-debug") (_need "boot-debug")
    QEMU_DEBUG=1 QEMU_MONITOR_SOCK="$PWD/{{monitor_sock}}" QEMU_GDB_SOCK="$PWD/{{gdb_sock}}" KERNEL_RELEASE=0 ROULETTE=0 just boot

[doc("Boot the live ISO from RAM with no disk attached, as bare metal runs it; spins the Wheel of Fate unless ROULETTE=0")]
boot-live: (_host "boot-live") (_need "boot-live") iso
    just _qemu-boot "interactive" "${VIDEO:-1}" {{iso}} {{fs_image}} QEMU_NO_ROOT_DISK=1 {{net_env}}

ui_shots_width  := env("UI_SHOTS_WIDTH", "1280")
ui_shots_height := env("UI_SHOTS_HEIGHT", "800")

[doc("Render the app icons the system and the apps ship, white glyphs on appkit's app tile, at 64 and 128 px; `just test-host` holds them to it")]
icons:
    {{host_cargo}} run -q -p slopos-icons

[doc("Boot the live ISO and save a PNG of every surface under builddir/ui-shots; name scenes to take only those, --no-install to stop the installer at review")]
ui-shots *ARGS: (_host "ui-shots") (_need "ui-shots")
    ROULETTE=0 QEMU_FB_AUTO=0 QEMU_FB_WIDTH={{ui_shots_width}} QEMU_FB_HEIGHT={{ui_shots_height}} just iso
    QEMU_BIN={{qemu_bin}} QEMU_SMP={{qemu_smp}} QEMU_MEM=2G QEMU_ACCEL={{qemu_accel}} \
    QEMU_CPU={{qemu_cpu}} GPU={{gpu}} OVMF_DIR={{ovmf_dir}} \
    QEMU_FB_AUTO=0 QEMU_FB_WIDTH={{ui_shots_width}} QEMU_FB_HEIGHT={{ui_shots_height}} \
        python3 scripts/ui_shots.py --iso {{iso}} --out {{build_dir}}/ui-shots \
        --width {{ui_shots_width}} --height {{ui_shots_height}} {{ARGS}}

[doc("Install check: on one disk in the bare-metal layout, register SlopOS's firmware entry, install a kernel into a boot slot, try it once, commit it, and roll back a slot that panics and one that aborts, each leaving its crash record; then try a base, which runs at once and writes nothing, and commit it, which a reboot keeps; end a trial with a rollback, which writes nothing; roll a base back, which runs at once too; and hand over one the kernel does not serve beside a kernel that does, which goes to the disk with that kernel in the spare slot, and which the kernel passes over for the previous; across the reboots of one QEMU, with the ESP untouched")]
test-install: (_host "test-install") (_need "test-install")
    #!/usr/bin/env bash
    set -euo pipefail
    TEST_CMDLINE="{{test_cmdline}} tests.run=*install*,*base_tests*" BOOTDISK_PANIC_ENTRY=1 \
        BOOTDISK_ROOT_IMAGE={{fs_image_tests}} just _boot-disk
    . scripts/lib/bootdisk.sh
    bootdisk_layout
    esp="$(bootdisk_partition_sha256 {{boot_disk}} "$ESP_TYPE")"
    log="{{build_dir}}/install.log"
    rc=0
    # A base install holds the tests base three times over, beside the one
    # the test repacks in /tmp. The root is the boot disk's own partition, as
    # on bare metal.
    timeout "${INSTALL_TIMEOUT_SECS:-1800}" \
        just _qemu-boot "test" "0" {{boot_disk}} {{fs_image_tests}} QEMU_ALLOW_REBOOT=1 BOOT_DISK_IMG={{boot_disk}} \
        QEMU_NO_ROOT_DISK=1 QEMU_MEM=2G >"$log" 2>&1 || rc=$?
    missing=0
    entry="$(grep -aoE 'INSTALL-FIRMWARE-ENTRY Boot[0-9A-F]{4}' "$log" | head -n1 | cut -d' ' -f2 || true)"
    for marker in "INSTALL-FIRMWARE-ENTRY ${entry:-Boot????} first" "INSTALL-STAGE 1: rebooting into slopos-b" \
        "INSTALL-THROUGH $entry at stage 1" "INSTALL-STAGE 2: rebooting into slopos-bad" "panic=reboot: resetting" \
        "INSTALL-THROUGH $entry at stage 2" "INSTALL-CRASH-RECORD /var/log/crash/" "INSTALL-STAGE 3: rebooting into slopos-abort" \
        "crash record: written" "INSTALL-THROUGH $entry at stage 3" "INSTALL-BASE-TRIED install-test-base-b at stage 3" \
        "INSTALL-BASE-COMMITTED install-test-base-b" "INSTALL-BASE-LIVE at stage 3" "INSTALL-STAGE 4: rebooting into the default" \
        "INSTALL-BASES at stage 4" "INSTALL-BASE-TRIED install-test-base-t at stage 4" "INSTALL-BASE-COMMITTED install-test-base-t" \
        "INSTALL-BASE-LIVE at stage 4" "INSTALL-STAGE 5: rebooting into the default" \
        "INSTALL-BASE-TRIED install-test-base-u at stage 5" "INSTALL-TRIAL-ENDED at stage 5" \
        "INSTALL-REFUSED a pair no kernel serves" "INSTALL-PAIR-ARMED slopos-a" \
        "INSTALL-BASE-INSTALLED install-test-base-c" "INSTALL-STAGE 6: rebooting into the default" \
        "BOOT: base previous (" "INSTALL-PASSED-OVER install-test-base-c" "INSTALL-REFUSED a kernel" \
        "INSTALL-REFUSED a base" \
        "not booted; its memory goes to the allocator" "KiB of the unused base are usable" \
        "ok 1 - boot_slot_install_commit_rollback"; do
        grep -aqF "$marker" "$log" || { echo "FAIL: '$marker' not in $log" >&2; missing=1; }
    done
    grep -aqE "ok [0-9]+ - [^ ]*test_base_unused_pages_are_usable_memory" "$log" ||
        { echo "FAIL: no boot graded the unused base's pages; see $log" >&2; missing=1; }
    window="$(bootdisk_partition {{boot_disk}} "$BOOT_TYPE")"
    read -r boot_at _ <<<"$window"
    export MTOOLS_SKIP_CHECK=1
    for slot in $SLOTS bad abort; do
        [ "$(mdir -b -i "{{boot_disk}}@@$boot_at" "::$SLOTS_DIR/$slot" | sed 's|.*/||')" = "$KERNEL_FILE" ] ||
            { echo "FAIL: $SLOTS_DIR/$slot holds more than its kernel" >&2; missing=1; }
    done
    bases="{{build_dir}}/install-bases"
    mkdir -p "$bases"
    for base in "$BASE_CURRENT" "$BASE_PREVIOUS"; do
        mcopy -o -i "{{boot_disk}}@@$boot_at" "::$base" "$bases/${base##*/}"
        "$(bootdisk_tool)" base "$bases/${base##*/}" >/dev/null || missing=1
    done
    grep -qx "build-tag install-test-base-b" < <("$(bootdisk_tool)" base "$bases/current.img") ||
        { echo "FAIL: the last rollback left $BASE_CURRENT other than base b, which ran before it" >&2; missing=1; }
    grep -qx "build-tag install-test-base-d" < <("$(bootdisk_tool)" base "$bases/previous.img") ||
        { echo "FAIL: $BASE_PREVIOUS is not the base the last rollback replaced" >&2; missing=1; }
    rm -rf "$bases"
    grep -aqE "crash record: [0-9]+ written to nvme[0-9]+n[0-9]+p[0-9]+ slot [0-9]+" "$log" ||
        { echo "FAIL: the panic wrote no crash record; see $log" >&2; missing=1; }
    grep -aq "not ok" "$log" && { echo "FAIL: a test failed; see $log" >&2; missing=1; }
    [ "$(bootdisk_partition_sha256 {{boot_disk}} "$ESP_TYPE")" = "$esp" ] ||
        { echo "FAIL: the ESP changed; a commit must touch no limine.conf" >&2; missing=1; }
    window="$(bootdisk_partition {{boot_disk}} "$ROOT_TYPE")"
    read -r start size <<<"$window"
    root="{{build_dir}}/install-root.img"
    dd if={{boot_disk}} of="$root" bs=1M iflag=skip_bytes,count_bytes skip="$start" count="$size" conv=sparse status=none
    scripts/check_fs_image.sh --map "$root" || missing=1
    [ "$missing" = 0 ] || exit 1
    echo "test-install: registered, installed, tried, committed and rolled back a kernel and a base, with the ESP untouched (qemu rc=$rc); log in $log"

[doc("Guest install check: the guest takes HEAD over git, builds its kernel and base on the self-hosting root, installs the base as the one every slot boots and the kernel into slot b, and boots them; that system pushes a commit the host fetches; then it commits the slot and rolls back a slot that panics")]
test-install-guest: (_host "test-install-guest") (_need "test-install-guest")
    #!/usr/bin/env bash
    set -euo pipefail
    [ -f "{{toolchain_image}}/slopos-toolchain.pkg" ] || { echo "FAIL: no toolchain image at {{toolchain_image}} — run just toolchain" >&2; exit 1; }
    git diff --quiet HEAD || { echo "FAIL: slot a is built from the working tree and the guest builds HEAD; commit or stash first" >&2; exit 1; }
    head="$(git rev-parse HEAD)"
    just _fs-image-selfhost
    # Slot a is the optimized tests kernel, as for test-selfhost: it is the
    # machine that runs the build.
    KERNEL_RELEASE=1 TEST_CMDLINE="{{dev_test_cmdline}} {{dev_watchdog}} tests.run=*install*" \
        BOOTDISK_PANIC_ENTRY=1 just _boot-disk
    log="{{build_dir}}/install-guest.log"
    push="$PWD/{{build_dir}}/install-guest-push.git"
    rm -rf "$push"
    rc=0
    # The self-hosting budget: under TCG the guest's build alone takes hours.
    timeout "${INSTALL_TIMEOUT_SECS:-28800}" \
        just _qemu-boot "test" "0" {{boot_disk}} {{fs_image_selfhost}} QEMU_ALLOW_REBOOT=1 BOOT_DISK_IMG={{boot_disk}} \
        GIT_PUSH_REPO="$push" QEMU_MEM="${QEMU_MEM:-{{dev_qemu_mem}}}" \
        >"$log" 2>&1 || rc=$?
    missing=0
    for marker in "INSTALL-COMMIT $head" "INSTALL-BUILT guest-" "INSTALL-STAGE 1: rebooting into slopos-b" "INSTALL-BOOTED " \
        "INSTALL-BASE guest-" "INSTALL-PUSHED " "INSTALL-STAGE 2: rebooting into slopos-bad" "panic=reboot: resetting" \
        "INSTALL-CRASH-RECORD /var/log/crash/" "INSTALL-STAGE 3: rebooting into slopos-abort" "crash record: written" \
        "ok 1 - boot_slot_install_commit_rollback"; do
        grep -aqF "$marker" "$log" || { echo "FAIL: '$marker' not in $log" >&2; missing=1; }
    done
    grep -aqE "crash record: [0-9]+ written to nvme[0-9]+n[0-9]+p[0-9]+ slot [0-9]+" "$log" ||
        { echo "FAIL: the panic wrote no crash record; see $log" >&2; missing=1; }
    grep -aq "not ok" "$log" && { echo "FAIL: a test failed; see $log" >&2; missing=1; }
    [ "$rc" != 124 ] || { echo "FAIL: timed out after ${INSTALL_TIMEOUT_SECS:-28800} s (INSTALL_TIMEOUT_SECS)" >&2; exit 1; }
    [ "$missing" = 0 ] || exit 1
    tag="$(grep -aoE 'INSTALL-BUILT guest-[0-9]+' "$log" | head -n1 | cut -d' ' -f2)"
    booted="$(grep -aE "BOOT: kernel .*/boot/b/kernel.elf \([0-9]+ bytes\), build tag $tag\b" "$log" | head -n1 || true)"
    [ -n "$booted" ] || { echo "FAIL: no boot of /boot/b/kernel.elf reports build tag $tag" >&2; exit 1; }
    # The ref comes from what the guest printed, so only the shape install_test
    # gives it reaches `git fetch` in this checkout.
    read -r _ pushed ref < <(grep -aoE 'INSTALL-PUSHED [0-9a-f]{40} [^[:space:]]+' "$log" | head -n1)
    [ "$ref" = "install-test/$tag" ] || { echo "FAIL: the guest pushed '$ref', not install-test/$tag" >&2; exit 1; }
    git fetch -q "$push" "refs/heads/$ref"
    [ "$(git rev-parse FETCH_HEAD)" = "$pushed" ] && [ "$(git rev-parse FETCH_HEAD^)" = "$head" ] ||
        { echo "FAIL: $ref in $push is not the guest's commit $pushed on $head" >&2; exit 1; }
    guest="{{build_dir}}/guest"
    mkdir -p "$guest"
    scripts/export_fs_file.sh src/slopos/builddir/kernel-tests.elf "{{fs_image_selfhost}}" "$guest/installed.elf"
    scripts/export_fs_file.sh src/slopos/builddir/initramfs-tests.cpio "{{fs_image_selfhost}}" "$guest/installed.cpio"
    . scripts/lib/bootdisk.sh
    bootdisk_layout
    window="$(bootdisk_partition {{boot_disk}} "$BOOT_TYPE")"
    read -r boot_at _ <<<"$window"
    mcopy -o -i "{{boot_disk}}@@$boot_at" "::$SLOTS_DIR/b/$KERNEL_FILE" "$guest/slot-b.elf"
    mcopy -o -i "{{boot_disk}}@@$boot_at" "::$BASE_CURRENT" "$guest/current.cpio"
    cmp "$guest/installed.elf" "$guest/slot-b.elf" ||
        { echo "FAIL: slot b does not hold the kernel the guest built" >&2; exit 1; }
    cmp "$guest/installed.cpio" "$guest/current.cpio" ||
        { echo "FAIL: $BASE_CURRENT is not the base the guest built" >&2; exit 1; }
    size="$(stat -c %s "$guest/installed.elf")"
    grep -qF "($size bytes)" <<<"$booted" ||
        { echo "FAIL: the booted kernel's size is not the guest build's $size bytes: $booted" >&2; exit 1; }
    base_size="$(stat -c %s "$guest/installed.cpio")"
    grep -aqF "BOOT: base current ($base_size bytes)" "$log" ||
        { echo "FAIL: no boot of $BASE_CURRENT reports the guest build's $base_size bytes" >&2; exit 1; }
    echo "test-install-guest: the guest built $head as $tag (kernel $size bytes, base $base_size bytes), booted it from slot b, pushed $pushed, committed the slot and rolled back a panicking slot (qemu rc=$rc); log in $log"

# Each disk: a QEMU on the NV-varstore OVMF with the medium on a USB stick
# installs, then one with the stick gone boots the disk, builds and installs
# the system and commits it; the varstore is kept between them, as a
# machine's flash is. The blank disk then takes a reinstall that keeps its
# root, and a boot after it. The optical disk is blank too, installed from
# the medium in a CD drive the kernel has no driver for, so without its
# payload.
[doc("Installer check: from the ISO on a USB stick, visible as sda and never offered, its payload partition read over USB, install SlopOS onto a blank disk (erase), beside another system (free space) and over an existing partition (reuse), then boot each disk with the stick gone, build and install the system there and commit it, and, from the stick again, check, mount and roll back the blank disk in the rescue shell, interrupt one at a terminal, and reinstall keeping its root; from the ISO in a CD drive the kernel cannot read, install onto a blank disk without the toolchain (optical); the host holds every table to sfdisk, every root to e2fsck, every FAT volume to fsck.fat and the other system's partitions, entries and files to their bytes. INSTALLER_PAYLOAD=0 installs without the toolchain and clones a slot instead of building one; names a subset: just test-installer foreign")]
test-installer *DISKS: (_host "test-installer") (_need "test-installer")
    #!/usr/bin/env bash
    set -euo pipefail
    payload=1
    [[ ! "${INSTALLER_PAYLOAD:-1}" =~ ^(0|false|off|no)$ ]] || payload=0
    # Copying the payload over emulated USB doubles the install's budget.
    install_budget="${INSTALLER_TIMEOUT_SECS:-$((1800 + 1800 * payload))}"
    if [ "$payload" = 1 ] && [ ! -f "{{toolchain_image}}/slopos-toolchain.pkg" ]; then
        echo "FAIL: no toolchain image at {{toolchain_image}} — run just toolchain, or INSTALLER_PAYLOAD=0" >&2
        exit 1
    fi
    # The optimized tests kernel: the installed system is the machine that
    # runs the build.
    KERNEL_RELEASE=1 just _iso-installer
    . scripts/lib/bootdisk.sh
    bootdisk_layout
    # Each check says what failed and answers non-zero, so one disk's failure
    # leaves the others to run.
    # One QEMU on the disk, from the medium when `$3` names one as
    # `stick:<image>` or `cdrom:<image>`, which must print each of the markers
    # after it and fail no test. A guest whose serial log stops growing is
    # ended rather than waited on for its whole budget: a build prints every
    # few seconds, and a blocked one never again.
    boot_once() {
        local log="$1" budget="$2" medium="$3" ok=0 marker runner size=-1 still=0
        local stall="${INSTALLER_STALL_SECS:-1800}"
        shift 3
        local how=(QEMU_ALLOW_REBOOT=1)
        case "$medium" in
            stick:*) how=(INSTALL_STICK="${medium#stick:}" INSTALL_STICK_WRITABLE="$writable") ;;
            cdrom:*) how=(INSTALL_CDROM="${medium#cdrom:}") ;;
        esac
        setsid timeout "$budget" \
            just _qemu-boot "test" "0" {{iso_installer}} "$disk" "${how[@]}" BOOT_DISK_IMG="$disk" \
            OVMF_VARS_FILE="$PWD/$vars" QEMU_NO_ROOT_DISK=1 QEMU_TEST_DISKS=0 \
            QEMU_MEM="${QEMU_MEM:-{{dev_qemu_mem}}}" >"$log" 2>&1 &
        runner=$!
        while kill -0 "$runner" 2>/dev/null; do
            sleep 30
            if [ "$(stat -c %s "$log")" = "$size" ]; then
                still=$((still + 30))
            else
                still=0
                size="$(stat -c %s "$log")"
            fi
            if [ "$still" -ge "$stall" ]; then
                echo "FAIL: $log has not grown in ${still}s; the guest is ended" >&2
                kill -TERM -- "-$runner" 2>/dev/null || true
                ok=1
                break
            fi
        done
        wait "$runner" || true
        for marker in "$@"; do
            grep -aqF "$marker" "$log" || { echo "FAIL: '$marker' not in $log" >&2; ok=1; }
        done
        ! grep -aq "not ok" "$log" || { echo "FAIL: a test failed; see $log" >&2; ok=1; }
        return "$ok"
    }
    # Limine's licence and notices beside the loader, byte for byte as the
    # release ships them.
    check_limine_notices() {
        local image="$1" disk="$2" path file ok=0
        for path in "$LOADER_LICENSE=LICENSE" "$LOADER_NOTICES=3RDPARTY.md"; do
            file="${path#*=}"
            path="${path%%=*}"
            MTOOLS_SKIP_CHECK=1 mtype -i "$image" "::${path//\\//}" 2>/dev/null |
                cmp -s - "{{limine_dir}}/$file" ||
                { echo "FAIL: $path on $disk is not Limine's $file" >&2; ok=1; }
        done
        return "$ok"
    }
    check_boot_layout() {
        local image="$1" disk="$2" slot base ok=0
        for slot in $SLOTS; do
            [ "$(MTOOLS_SKIP_CHECK=1 mdir -b -i "$image" "::$SLOTS_DIR/$slot" | sed 's|.*/||')" = "$KERNEL_FILE" ] ||
                { echo "FAIL: $SLOTS_DIR/$slot on $disk holds more than its kernel" >&2; ok=1; }
        done
        for base in "$BASE_CURRENT" "$BASE_PREVIOUS"; do
            MTOOLS_SKIP_CHECK=1 mcopy -o -i "$image" "::$base" "$image.base" &&
                "$(bootdisk_tool)" base "$image.base" >/dev/null ||
                { echo "FAIL: $base on $disk is no base" >&2; ok=1; }
        done
        rm -f "$image.base"
        return "$ok"
    }
    # The table whole, every FAT volume SlopOS wrote clean, the ESP carrying
    # Limine's notices, the boot partition in the layout, and the root clean,
    # at rest and with the base's mount points sealed.
    check_disk() {
        local disk="$1" kind="$2" window start size image type dir flags said ok=0
        said="$(sfdisk --verify "$disk" 2>&1)" && grep -qF "No errors detected" <<<"$said" ||
            { echo "FAIL: sfdisk finds $disk's table wrong: $said" >&2; ok=1; }
        image="{{build_dir}}/installer-$kind-part.img"
        for type in "$ESP_TYPE" "$BOOT_TYPE" "$ROOT_TYPE"; do
            window="$(bootdisk_partition "$disk" "$type")" ||
                { echo "FAIL: $disk holds no partition of type $type" >&2; ok=1; continue; }
            read -r start size <<<"$window"
            dd if="$disk" of="$image" bs=1M iflag=skip_bytes,count_bytes skip="$start" count="$size" \
                conv=sparse status=none || { echo "FAIL: reading $type of $disk" >&2; ok=1; continue; }
            if [ "$type" != "$ROOT_TYPE" ]; then
                fsck.fat -n "$image" >/dev/null 2>&1 ||
                    { echo "FAIL: fsck.fat finds the $type volume on $disk wrong" >&2; ok=1; }
                [ "$type" != "$ESP_TYPE" ] || check_limine_notices "$image" "$disk" || ok=1
                [ "$type" != "$BOOT_TYPE" ] || check_boot_layout "$image" "$disk" || ok=1
                continue
            fi
            scripts/check_fs_image.sh --map "$image" || ok=1
            for dir in /bin /sbin /lib /usr/bin /usr/share /etc/ssl; do
                flags="$(debugfs -R "stat $dir" "$image" 2>/dev/null |
                    sed -n 's/.*Flags: \(0x[0-9a-f]*\).*/\1/p' | head -n 1)"
                (( ${flags:-0} & 0x10 )) || { echo "FAIL: $dir on the root is not sealed" >&2; ok=1; }
            done
        done
        rm -f "$image"
        return "$ok"
    }
    # The root as large as the install asked, the crash partition after it,
    # and the rest of the disk free.
    check_root_size() {
        local disk="$1" log="$2" asked root crash start size crash_start crash_size sector last free
        asked="$(sed -n 's/.*INSTALLER-ROOT-SIZE \([0-9]*\).*/\1/p' "$log" | head -n 1)"
        root="$(bootdisk_partition "$disk" "$ROOT_TYPE")" &&
            crash="$(bootdisk_partition "$disk" "$CRASH_TYPE")" ||
            { echo "FAIL: $disk holds no root and crash partition" >&2; return 1; }
        read -r start size <<<"$root"
        read -r crash_start crash_size <<<"$crash"
        sector="$(sfdisk --dump "$disk" | sed -n 's/^sector-size: *//p')"
        last="$(sfdisk --dump "$disk" | sed -n 's/^last-lba: *//p')"
        free=$(( (last + 1) * sector - crash_start - crash_size ))
        [ -n "$asked" ] && [ "$size" = "$asked" ] && [ "$crash_start" = $((start + size)) ] &&
            [ "$free" -ge $((1 << 30)) ] ||
            { echo "FAIL: the root is $size bytes at $start, asked ${asked:-nothing}; the crash partition at $crash_start; $free bytes free after it" >&2; return 1; }
    }
    # What the disk held before the install, against what it holds after.
    check_kept() {
        local disk="$1" kind="$2" keep="$1.foreign" window start size file old new ok=0
        new="$(sfdisk --dump "$disk")"
        case "$kind" in
            foreign)
                for name in "EFI system partition" "foreign data"; do
                    old="$(grep -F "name=\"$name\"" "$disk.before" || true)"
                    [ -n "$old" ] && [ "$old" = "$(grep -F "name=\"$name\"" <<<"$new")" ] ||
                        { echo "FAIL: the table's entry for \"$name\" changed or is gone" >&2; ok=1; }
                done
                window="$(sed -n 's/.*start= *\([0-9]*\), size= *\([0-9]*\),.*name="foreign data".*/\1 \2/p' <<<"$new")"
                read -r start size <<<"$window"
                [ "$(dd if="$disk" bs=512 skip="$start" count="$size" status=none | sha256sum | cut -d' ' -f1)" = \
                    "$(cat "$keep/data.sha256")" ] ||
                    { echo "FAIL: the installer changed the other system's partition" >&2; ok=1; }
                window="$(bootdisk_partition "$disk" "$ESP_TYPE")" ||
                    { echo "FAIL: $disk holds no ESP" >&2; return 1; }
                read -r start _ <<<"$window"
                for file in BOOTX64.EFI grub.cfg; do
                    MTOOLS_SKIP_CHECK=1 mcopy -n -i "$disk@@$start" "::/EFI/other/$file" "$keep/$file.after" &&
                        cmp -s "$keep/$file" "$keep/$file.after" ||
                        { echo "FAIL: the installer changed /EFI/other/$file" >&2; ok=1; }
                done
                ! MTOOLS_SKIP_CHECK=1 mdir -i "$disk@@$start" ::/EFI/BOOT >/dev/null 2>&1 ||
                    { echo "FAIL: the installer wrote the removable-media path on a shared ESP" >&2; ok=1; }
                ;;
            reuse)
                read -r start old <<<"$(sed -n 's/.*start= *\([0-9]*\),.*uuid=\([0-9A-F-]*\),.*name="installer-test-root".*/\1 \2/p' "$disk.before")"
                new="$(grep -E "start= *$start," <<<"$new" | sed -n 's/.*uuid=\([0-9A-F-]*\),.*/\1/p')"
                [ -n "$old" ] && [ -n "$new" ] && [ "$old" != "$new" ] ||
                    { echo "FAIL: the reused root kept the PARTUUID $old the other system knew it by" >&2; ok=1; }
                ;;
        esac
        return "$ok"
    }
    failed=0
    for kind in {{ if DISKS == "" { "blank foreign reuse optical" } else { DISKS } }}; do
        echo "── $kind ──"
        disk="{{build_dir}}/installer-$kind.img"
        vars="{{build_dir}}/installer-$kind.vars"
        logs="{{build_dir}}/installer-$kind"
        scripts/make_installer_disk.sh "${kind/optical/blank}" "$disk" ||
            { echo "FAIL: $kind: no disk to install onto" >&2; failed=1; continue; }
        sfdisk --dump "$disk" >"$disk.before" 2>/dev/null || : >"$disk.before"
        rm -f "$vars"
        missing=0
        # The stick is sda beside the disk and never offered: write-protected,
        # but on the blank disk's install a writable copy, which only its GPT
        # disk GUID excludes and which must come back as it was built.
        medium="stick:{{iso_installer}}" writable=0 passed_over="ReadOnly"
        if [ "$kind" = blank ]; then
            stick="{{build_dir}}/installer-stick.img" writable=1 passed_over="Medium"
            medium="stick:$stick"
            cp {{iso_installer}} "$stick"
        fi
        built="$payload"
        markers=("INSTALLER-INSTALLED" "ok 1 - installed_built_and_committed"
            "offered slopos-essentials to the root" "installer:   e2fsck: Pass 5: ")
        [ "$kind" != foreign ] || markers+=("INSTALLER-REVIEWED-CHANGED" "INSTALLER-ROOT-SIZE ")
        [ "$kind" != reuse ] || markers+=("INSTALLER-SERVED-LEFT")
        if [ "$kind" = optical ]; then
            medium="cdrom:{{iso_installer}}" built=0
            markers+=("INSTALL: no disk carries the medium's GPT disk GUID"
                "the medium carries no toolchain")
        elif [ "$payload" = 1 ]; then
            markers+=("INSTALLER-NOT-OFFERED /dev/sda: $passed_over" "INSTALL: the payload sda"
                " is at /media/payload (" "offered slopos-toolchain to the root")
        else
            markers+=("INSTALLER-NOT-OFFERED /dev/sda: $passed_over"
                "INSTALL: the medium's disk carries no payload" "the medium carries no toolchain")
        fi
        boot_once "$logs-install.log" "$install_budget" "$medium" "${markers[@]}" || missing=1
        if [ "$writable" = 1 ]; then
            cmp -s "$stick" {{iso_installer}} ||
                { echo "FAIL: the install wrote to the writable stick it booted from" >&2; missing=1; }
            rm -f "$stick"
            writable=0
        fi
        if [ "$missing" = 0 ]; then
            # The build's budget: under TCG the guest's build alone takes hours.
            budget=1800
            [ "$built" = 0 ] || budget=28800
            markers=("INSTALLER-BOOTED slopos-a" "INSTALLER-LOG /var/log/installer.log" "INSTALLER-SHOWN slopos-essentials"
                "INSTALLER-STAGE 2: rebooting into slopos-b"
                "INSTALLER-COMMITTED slopos-b" "ok 1 - installed_built_and_committed")
            [ "$built" = 0 ] || markers+=("INSTALLER-SHOWN slopos-toolchain" "INSTALLER-BUILT guest-" "INSTALLER-RUNS " "INSTALLER-RUNS-BASE guest-")
            [ "$kind" != foreign ] || markers+=("INSTALLER-FOREIGN-KEPT")
            boot_once "$logs-boot.log" "${INSTALLER_BOOT_TIMEOUT_SECS:-$budget}" "" "${markers[@]}" || missing=1
            [ "$built" = 1 ] || ! grep -aqF "INSTALLER-BUILT" "$logs-boot.log" ||
                { echo "FAIL: $kind: the disk built a system with no toolchain installed" >&2; missing=1; }
            check_disk "$disk" "$kind" || missing=1
        fi
        [ "$kind" != foreign ] || check_root_size "$disk" "$logs-install.log" || missing=1
        check_kept "$disk" "$kind" || missing=1
        if [ "$missing" = 0 ] && [ "$kind" = blank ]; then
            # The firmware boots SlopOS first now; a person picks the stick
            # from its boot menu, which a fresh varstore stands in for.
            rm -f "$vars"
            markers=("INSTALLER-NOT-OFFERED /dev/sda: ReadOnly"
                "INSTALLER-RESCUED /dev/" "INSTALLER-RESCUED at a terminal"
                "INSTALLER-INSTALLED Reinstall" "ok 1 - installed_built_and_committed"
                "offers this medium's slopos-essentials already" "installer:   e2fsck: Pass 5: ")
            [ "$payload" = 0 ] ||
                markers+=("offers this medium's slopos-toolchain already" "the root has a /src already")
            boot_once "$logs-reinstall.log" "$install_budget" "stick:{{iso_installer}}" \
                "${markers[@]}" || missing=1
            [ "$missing" = 1 ] ||
                boot_once "$logs-reinstalled.log" "$install_budget" "" \
                    "INSTALLER-KEPT" "INSTALLER-LOG /var/log/installer.log" \
                    "ok 1 - installed_built_and_committed" || missing=1
            check_disk "$disk" "$kind" || missing=1
        fi
        if [ "$missing" = 0 ]; then
            loop="built and installed the system"
            [ "$built" = 1 ] || loop="cloned slot a"
            [ "$kind" != blank ] || loop="$loop, then reinstalled keeping the root"
            from="the stick"
            [ "$kind" != optical ] || from="the CD without its payload"
            echo "test-installer: $kind: installed from $from, booted from the disk, $loop"
            rm -rf "$disk" "$disk.foreign" "$disk.before" "$vars"
        else
            echo "FAIL: $kind; logs in $logs-*.log, the disk at $disk" >&2
            failed=1
        fi
    done
    exit "$failed"

[doc("Boot the live ISO headless for BOOT_LOG_TIMEOUT seconds, serial log in test_output.log; fails unless /sbin/init launched")]
boot-log: (_host "boot-log") (_need "boot-log") iso
    #!/usr/bin/env bash
    set -euo pipefail
    just _qemu-boot "logged" "0" {{iso}} {{fs_image}} "BOOT_LOG_TIMEOUT={{boot_log_timeout}} LOG_FILE={{log_file}} QEMU_NO_ROOT_DISK=1"
    grep -q "USERLAND: launched /sbin/init" "{{log_file}}" ||
        { echo "boot-log: /sbin/init did not launch; the log is {{log_file}}" >&2; exit 1; }

# The `debug-*` recipes attach to a QEMU already running under `boot-debug`;
# they never rebuild.

[doc("Capture all-CPU backtraces from the running kernel (writes builddir/freeze-gdb.log)")]
debug-bt: (_host "debug-bt") (_need "debug-bt")
    @test -f {{kernel_elf}} || { echo "missing {{kernel_elf}} — run 'just boot-debug' first" >&2; exit 1; }
    @test -S "{{gdb_sock}}" || { echo "no GDB socket at {{gdb_sock}} — boot with 'just boot-debug' first" >&2; exit 1; }
    @echo "Attaching to QEMU GDB stub at {{gdb_sock}}…"
    gdb -q {{kernel_elf}} \
        -ex 'set pagination off' \
        -ex 'target remote {{gdb_sock}}' \
        -ex 'info threads' \
        -ex 'thread apply all bt 30' \
        -ex 'detach' \
        -ex 'quit' 2>&1 | tee {{build_dir}}/freeze-gdb.log
    @echo "Wrote {{build_dir}}/freeze-gdb.log"

[doc("Interactive GDB attached to the running kernel (Ctrl-D to exit)")]
debug-gdb: (_host "debug-gdb") (_need "debug-gdb")
    @test -f {{kernel_elf}} || { echo "missing {{kernel_elf}} — run 'just boot-debug' first" >&2; exit 1; }
    @test -S "{{gdb_sock}}" || { echo "no GDB socket at {{gdb_sock}} — boot with 'just boot-debug' first" >&2; exit 1; }
    gdb -q {{kernel_elf}} \
        -ex 'set pagination off' \
        -ex 'target remote {{gdb_sock}}'

[doc("Connect to the QEMU monitor socket — info cpus, cpu N, info registers, …")]
debug-monitor: (_host "debug-monitor") (_need "debug-monitor")
    @test -S "{{monitor_sock}}" || { echo "no monitor socket at {{monitor_sock}} — boot with 'just boot-debug' first" >&2; exit 1; }
    @echo "Connecting to QEMU monitor — type 'quit' or Ctrl-D to detach…"
    socat - "UNIX-CONNECT:{{monitor_sock}}"

# Record/replay needs TCG + smp=1 for icount, so it cannot capture SMP-only races.

# These compare one emulated clock against another, which icount decouples;
# skipping them lets the "tests" boot step pass so recording reaches the
# userland phase.
rr_skip := "slopos_core::syscall::tests::test_kill_process_group_semantics,slopos_drivers::tests::apic_timer_tests::test_lapic_timer_tick_rate_reasonable"

[doc("Record a deterministic test run to builddir/replay.bin (TCG, smp=1)")]
rr-record: (_host "rr-record") (_need "rr-record")
    TEST_CMDLINE="{{test_cmdline}} tests.skip={{rr_skip}}" just _iso-tests
    scripts/qemu_rr.sh record "{{iso_tests}}" "{{fs_image_tests}}"

[doc("Replay builddir/replay.bin under interactive GDB (gdbstub halted on a Unix socket in the build directory)")]
rr-replay: (_host "rr-replay") (_need "rr-replay")
    @test -f {{build_dir}}/replay.bin || { echo "no recording — run 'just rr-record' first" >&2; exit 1; }
    QEMU_GDB_SOCK="$PWD/{{gdb_sock}}" scripts/qemu_rr.sh replay "{{iso_tests}}" "{{fs_image_tests}}" &
    sleep 2
    -QEMU_GDB_SOCK="{{gdb_sock}}" gdb -q -x scripts/gdb/slopos.gdb
    -pkill -f 'rr=replay'

[doc("Batch reverse-debug: run to fault; pass WATCH=<VA> to reverse-find its writer")]
rr-gdb WATCH='0': (_host "rr-gdb") (_need "rr-gdb")
    @test -f {{build_dir}}/replay.bin || { echo "no recording — run 'just rr-record' first" >&2; exit 1; }
    QEMU_GDB_SOCK="$PWD/{{gdb_sock}}" scripts/qemu_rr.sh replay "{{iso_tests}}" "{{fs_image_tests}}" &
    sleep 2
    -QEMU_GDB_SOCK="{{gdb_sock}}" gdb -q -batch -ex 'set $watch_va = {{WATCH}}' -x scripts/gdb/find_corruptor.gdb 2>&1 | tee {{build_dir}}/rr-session.log
    -pkill -f 'rr=replay'

# Idempotent — Go's build cache makes warm rebuilds ~50ms — so every `test*`
# recipe below can depend on it unconditionally.
_build-run-tests:
    mkdir -p {{build_dir}}
    cd tools/run_tests && go build -o ../../{{build_dir}}/run_tests .

[doc("Run the SlopOS test harness — live progress bar, per-failure detail; pass a 'glob' filter as the positional argument")]
test FILTER='': (_host "test") (_need "test") _build-run-tests
    {{build_dir}}/run_tests --filter "{{FILTER}}"

[doc("Re-run only the tests that failed on the previous `just test` invocation.")]
test-rerun-failed: (_host "test-rerun-failed") (_need "test-rerun-failed") _build-run-tests
    {{build_dir}}/run_tests --rerun-failed

[doc("Same as `just test` but dump captured klog of every test (not only failures).")]
test-verbose FILTER='': (_host "test-verbose") (_need "test-verbose") _build-run-tests
    {{build_dir}}/run_tests --verbose --filter "{{FILTER}}"

[doc("Suppress per-test output; render only failures + summary.")]
test-quiet FILTER='': (_host "test-quiet") (_need "test-quiet") _build-run-tests
    {{build_dir}}/run_tests --quiet --filter "{{FILTER}}"

[doc("Passthrough QEMU stdout verbatim — KTAP and klog interleaved. Last-resort debugging.")]
test-raw: (_host "test-raw") (_need "test-raw") _build-run-tests
    {{build_dir}}/run_tests --raw

[doc("Append one JSON event per line to PATH (machine-consumable).")]
test-json PATH: (_host "test-json") (_need "test-json") _build-run-tests
    {{build_dir}}/run_tests --json "{{PATH}}"

[doc("Skip the kernel-side test phase; run only the userland tests.")]
test-userland-only: (_host "test-userland-only") (_need "test-userland-only") _iso-tests-userland-only _build-run-tests
    {{build_dir}}/run_tests --no-build --iso "{{iso_tests}}" --fs-image "{{fs_image_tests}}"

# Parsed here: after the recipe name, just passes `NAME=value` through as a
# literal argument rather than setting anything.
[positional-arguments]
[doc("Run the suite on a tests kernel built elsewhere, e.g. by the guest, without building one: just test-elf [ELF=]builddir/guest-tests.elf [BASE=<tests base.cpio>] ['glob']")]
test-elf +ARGS: (_host "test-elf") (_need "test-elf") _fs-image _fs-image-tests _initramfs-tests _build-run-tests
    #!/usr/bin/env bash
    set -euo pipefail
    elf="" base="{{initramfs_tests}}" filter=""
    for arg in "$@"; do
        case "$arg" in
            ELF=*) elf="${arg#ELF=}" ;;
            BASE=*) base="${arg#BASE=}" ;;
            *) if [ -z "$elf" ] && [ -f "$arg" ]; then elf="$arg"; else filter="$arg"; fi ;;
        esac
    done
    [ -n "$elf" ] || { echo "usage: just test-elf ELF=<kernel> [BASE=<tests base.cpio>] ['glob']" >&2; exit 2; }
    KERNEL_ELF="$elf" LIMINE_DIR={{limine_dir}} INITRAMFS_FILE="$base" \
    QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
    QEMU_FB_AUTO={{qemu_fb_auto}} QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
    QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
        scripts/build_iso.sh "{{iso_elf_tests}}" "{{build_dir}}" "{{test_cmdline_effective}}${filter:+ tests.run=$filter}"
    {{build_dir}}/run_tests --no-build --iso "{{iso_elf_tests}}" --fs-image "{{fs_image_tests}}"

# In the body, not a dependency: `_iso-tests` rebuilds the fs image, which must not happen between the boots.
[doc("Two-boot persistence check: write+fsync, power down, boot the same image, read the payload back")]
test-persist: (_host "test-persist") (_need "test-persist") _build-run-tests
    #!/usr/bin/env bash
    set -euo pipefail
    TEST_CMDLINE="{{test_cmdline}} tests.run=*persist*" just _iso-tests
    echo "── boot 1: seed ──"
    {{build_dir}}/run_tests --no-build --iso "{{iso_tests}}" --fs-image "{{fs_image_tests}}"
    scripts/check_fs_image.sh --map "{{fs_image_tests}}"
    echo "── boot 2: verify (same image, no rebuild) ──"
    # `set -e` must not abort: a failing boot 2 is what this recipe reports.
    rc=0
    {{build_dir}}/run_tests --no-build --iso "{{iso_tests}}" --fs-image "{{fs_image_tests}}" \
        --raw --no-color > {{build_dir}}/persist-boot2.log 2>&1 || rc=$?
    tail -n 40 {{build_dir}}/persist-boot2.log
    if [ "$rc" -eq 0 ] && grep -q "PERSIST: verified" {{build_dir}}/persist-boot2.log; then
        echo "PASS: the payload survived the reboot"
    else
        echo "FAIL: the payload did not survive the reboot (boot 2 exit $rc) — full log in {{build_dir}}/persist-boot2.log" >&2
        exit 1
    fi

# The ISO is built in the body, not as a dependency, so it carries this
# cmdline: the test runs only when named exactly, since it ends the machine.
[doc("Rude-exit check: a boot fsyncs a file into the root's journal and dies holding it; the host's e2fsck must replay it")]
test-rude-exit: (_host "test-rude-exit") (_need "test-rude-exit") _build-run-tests
    #!/usr/bin/env bash
    set -euo pipefail
    TEST_CMDLINE="{{test_cmdline}} tests.run=slopos_fs::tests::rude_exit::test_ext4_rude_exit" just _iso-tests
    # `set -e` must not abort: the boot ends mid-run on purpose.
    {{build_dir}}/run_tests --no-build --iso "{{iso_tests}}" --fs-image "{{fs_image_tests}}" \
        --raw --no-color > {{build_dir}}/rude-exit.log 2>&1 || true
    if ! grep -q "RUDE_EXIT: committed" {{build_dir}}/rude-exit.log; then
        tail -n 40 {{build_dir}}/rude-exit.log
        echo "FAIL: the boot never committed its file — full log in {{build_dir}}/rude-exit.log" >&2
        exit 1
    fi
    printf 'slopos-rude-exit\n' > {{build_dir}}/rude-exit.payload
    scripts/check_fs_replay.sh "{{fs_image_tests}}" /rude-exit {{build_dir}}/rude-exit.payload

# The ISO names the explicit tests, which run only when named since the host
# must pull and plug devices for them.
[doc("USB check: both QEMU xHCI models, qemu-xhci on MSI-X and nec-usb-xhci on MSI, each with a stick at every speed, QEMU's hub with two devices behind it and a full-speed keyboard, and an ext4 stick and a read-only drive; the guest must enumerate every device and bind every stick, through two rounds of QMP pulls and plugs give back every slot, page and claim, keep what it fsynced on the ext4 stick across a pull mid-write, mount the read-only drive read-only, then reset each controller")]
test-usb: (_host "test-usb") (_need "test-usb") _initramfs-tests (_kernel kernel_variant_tests kernel_features_tests)
    #!/usr/bin/env bash
    set -euo pipefail
    tests=slopos_drivers::tests::usb_tests::test_usb_01_controllers_run
    tests+=,slopos_drivers::tests::usb_tests::test_usb_02_every_device_enumerates
    tests+=,slopos_drivers::tests::usb_tests::test_usb_03_held_keys_repeat
    tests+=,slopos_drivers::tests::usb_tests::test_usb_04_caps_lock_lights_every_keyboard
    tests+=,slopos_drivers::tests::usb_tests::test_usb_05_sysrq_runs_a_command
    tests+=,slopos_drivers::tests::usb_tests::test_usb_06_pointers_share_the_cursor
    tests+=,slopos_drivers::tests::usb_tests::test_usb_07_pulled_keyboard_releases_shift
    tests+=,slopos_drivers::tests::usb_tests::test_usb_08_nic_takes_a_lease
    tests+=,slopos_drivers::tests::usb_tests::test_usb_09_pulled_devices_leave
    tests+=,slopos_drivers::tests::usb_tests::test_usb_10_plugged_devices_return
    tests+=,slopos_drivers::tests::usb_tests::test_usb_11_pulled_again
    tests+=,slopos_drivers::tests::usb_tests::test_usb_12_plugged_again
    tests+=,slopos_core::utests::utest_usb_disk
    tests+=,slopos_core::utests::utest_usb_net
    tests+=,slopos_core::utests::utest_usb_shell
    tests+=,slopos_drivers::tests::usb_tests::test_usb_13_shutdown_resets
    KERNEL_ELF={{kernel_elf_tests}} LIMINE_DIR={{limine_dir}} INITRAMFS_FILE={{initramfs_tests}} \
    QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
    QEMU_FB_AUTO={{qemu_fb_auto}} QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
    QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
        scripts/build_iso.sh "{{iso_usb}}" "{{build_dir}}" \
            "tests=on tests.shutdown=on tests.verbosity=summary boot.debug=on roulette=skip root=initramfs tests.run=$tests"
    QEMU_NO_ROOT_DISK=1 QEMU_TEST_DISKS=0 python3 scripts/test_usb.py --iso "{{iso_usb}}" \
        --build-dir "{{build_dir}}" --log "{{build_dir}}/usb.log" --tests "$tests"

# The capacity check: one boot with a 16 GiB volume attached as nvme0n3,
# which the suite mounts, measures and grades. Separate from `just test`
# because the image takes minutes to build once and is then preserved; the
# per-run ratchet that CI does grade is `run_tests gate fsperf` on the suite's capture.
[doc("Capacity check: mount and write a 16 GiB volume, then grade the mount and write cost")]
test-capacity: (_host "test-capacity") (_need "test-capacity") _build-run-tests _fs-image-capacity
    #!/usr/bin/env bash
    set -euo pipefail
    TEST_CMDLINE="{{test_cmdline}} tests.run=*capacity*" just _iso-tests
    # The silence guard is the wrong instrument here: the capacity fill is one
    # test that legitimately runs for minutes emitting nothing, and a host
    # still flushing 1.35 GB of freshly written image makes the guest's
    # fsync-per-create workload queue behind it. Silence is not a hang.
    rc=0
    CAPACITY_IMG="$PWD/{{fs_image_capacity}}" QEMU_MEM="${QEMU_MEM:-{{capacity_qemu_mem}}}" \
        {{build_dir}}/run_tests --no-build --iso "{{iso_tests}}" --fs-image "{{fs_image_tests}}" \
        --silence-secs 900 --timeout-secs 1800 \
        --raw --no-color > {{build_dir}}/capacity.log 2>&1 || rc=$?
    tail -n 30 {{build_dir}}/capacity.log
    [ "$rc" -eq 0 ] || { echo "FAIL: the capacity boot exited $rc — full log in {{build_dir}}/capacity.log" >&2; exit 1; }
    {{build_dir}}/run_tests gate fsperf --log {{build_dir}}/capacity.log --require-capacity
    scripts/check_fs_image.sh "{{fs_image_capacity}}"

# Two boots of one image, as test-persist: the first climbs the ladder and
# leaves a clone on /, the second reads it back and climbs the ladder again.
# Separate from `just test`, which runs the same utests on a root with no
# toolchain and no clone, and they pass by saying so.
[doc("Toolchain check at 6G on the self-hosting root: install the toolchain image the host built and hold it to its root, hold the clone to its vendored crates, climb the ladder (rustc, rustc+cc, cargo with a build script and a proc macro, cargo fetching a git dependency through libgit2 and a crate over HTTPS from a loopback sparse registry, clang, git reading the clone and reaching the host, ssh and git over ssh to the host's sshd, git cloning GitHub, cargo resolving the lockfiles from crates.io over HTTPS, a bash script, a Ninja graph, a CMake project, the toolchain's identity against the clone's pins, just running a justfile and refusing `just boot` in the clone, cargo fmt formatting a crate and cargo clippy linting one), and find a clone made on / intact after a power-off")]
test-toolchain: (_host "test-toolchain") (_need "test-toolchain") _build-run-tests
    #!/usr/bin/env bash
    set -euo pipefail
    just _fs-image-selfhost
    free="$(dumpe2fs -h "{{fs_image_selfhost}}" 2>/dev/null | awk -F: '/^Free blocks:/ {f=$2} /^Block size:/ {b=$2} END {print f * b}')"
    [ "$free" -ge "$(numfmt --from=iec {{root_free_floor}})" ] ||
        { echo "FAIL: the self-hosting root has ${free}B free, under the {{root_free_floor}} floor" >&2; exit 1; }
    TEST_CMDLINE="{{dev_test_cmdline}} {{dev_watchdog}} {{test_cmdline_extra}} tests.run=*toolchain*,*reboot_clone*" just _iso-tests
    push="$PWD/{{build_dir}}/toolchain-push.git"
    # Only the toolchain's ssh dials the peer, so only then is sshd needed.
    ssh_peer=""
    [ -f "{{toolchain_image}}/slopos-toolchain.pkg" ] && ssh_peer="$PWD/{{ladder_sshd}}"
    for boot in 1 2; do
        echo "── boot $boot ──"
        log="{{build_dir}}/toolchain-boot$boot.log"
        rm -rf "$push"
        # The checkout's objects as an alternate: receive-pack offers its refs
        # as haves, so the guest pushes one commit rather than the history.
        git init -q --bare "$push"
        git rev-parse --path-format=absolute --git-path objects >"$push/objects/info/alternates"
        rc=0
        GIT_PUSH_REPO="$push" GIT_SSH_PEER="$ssh_peer" QEMU_MEM="${QEMU_MEM:-{{dev_qemu_mem}}}" \
            {{build_dir}}/run_tests --no-build --iso "{{iso_tests}}" --fs-image "{{fs_image_selfhost}}" \
            --timeout-secs 3600 --silence-secs 1800 --raw --no-color >"$log" 2>&1 || rc=$?
        tail -n 30 "$log"
        [ "$rc" -eq 0 ] || { echo "FAIL: boot $boot exited $rc — full log in $log" >&2; exit 1; }
        scripts/check_fs_image.sh --map "{{fs_image_selfhost}}"
        # git rides the toolchain: without one there is no clone to grade.
        [ -f "{{toolchain_image}}/slopos-toolchain.pkg" ] || exit 0
        grep -aq 'git_reads_the_clone_and_reaches_the_host # git status: clean' "$log" ||
            { echo "FAIL: the seeded clone is not clean in the guest — see $log" >&2; exit 1; }
        pushed="$(grep -aoE 'ssh_carries_git_to_the_host # SSH-PUSHED [0-9a-f]{40}' "$log" | awk '{print $NF}' || true)"
        landed="$(git -C "$push" rev-parse -q --verify refs/heads/ladder-ssh || true)"
        [ -n "$pushed" ] && [ "$pushed" = "$landed" ] ||
            { echo "FAIL: boot $boot pushed '${pushed:-nothing}' over ssh and $push holds '${landed:-nothing}' at refs/heads/ladder-ssh — see $log and {{ladder_sshd}}/sshd.log" >&2; exit 1; }
        parent="$(git -C "$push" rev-parse -q --verify 'refs/heads/ladder-ssh^' || true)"
        [ "$parent" = "$(git rev-parse HEAD)" ] ||
            { echo "FAIL: boot $boot pushed $pushed on '${parent:-no parent}', not on HEAD $(git rev-parse HEAD)" >&2; exit 1; }
    done
    written="$(grep -aoE 'a_clone_survives_a_reboot # CLONE-WRITTEN [0-9a-f]{40}' "{{build_dir}}/toolchain-boot1.log" | awk '{print $NF}' || true)"
    survived="$(grep -aoE 'a_clone_survives_a_reboot # CLONE-SURVIVED [0-9a-f]{40}' "{{build_dir}}/toolchain-boot2.log" | awk '{print $NF}' || true)"
    [ -n "$written" ] && [ "$written" = "$survived" ] ||
        { echo "FAIL: boot 1 committed '${written:-nothing}' in /home/user/clone and boot 2 found '${survived:-nothing}'" >&2; exit 1; }
    echo "test-toolchain: the ladder held on both boots, and the clone's commit $written survived the power-off"

[doc("Self-hosting check: the guest takes HEAD over git, builds the dev and tests systems — kernel, userland and base — on the self-hosting root and grades its own build with `just precommit`; the host holds the root to e2fsck, confirms the ELF gates on both kernels and runs the suite on the guest's tests kernel and base")]
test-selfhost: (_host "test-selfhost") (_need "test-selfhost") _build-run-tests
    #!/usr/bin/env bash
    set -euo pipefail
    [ -f "{{toolchain_image}}/slopos-toolchain.pkg" ] || { echo "FAIL: no toolchain image at {{toolchain_image}} — run just toolchain" >&2; exit 1; }
    git diff --quiet HEAD || { echo "FAIL: the guest builds HEAD and the host grades it with the working tree's gates and tests; commit or stash first" >&2; exit 1; }
    head="$(git rev-parse HEAD)"
    just _fs-image-selfhost
    # The machine running the build boots the optimized tests kernel: a
    # dev-profile one spends ten times as long in every syscall and fault.
    KERNEL_RELEASE=1 TEST_CMDLINE="{{dev_test_cmdline}} {{dev_watchdog}} {{test_cmdline_extra}} tests.run=*install_toolchain*,*selfhost*" just _iso-tests
    rc=0
    push="$PWD/{{build_dir}}/selfhost-push.git"
    rm -rf "$push"
    GIT_PUSH_REPO="$push" QEMU_MEM="${QEMU_MEM:-{{dev_qemu_mem}}}" \
        {{build_dir}}/run_tests --no-build --iso "{{iso_tests}}" --fs-image "{{fs_image_selfhost}}" \
        --timeout-secs "${SELFHOST_TIMEOUT_SECS:-28800}" --silence-secs 0 --raw --no-color > {{build_dir}}/selfhost.log 2>&1 || rc=$?
    tail -n 30 {{build_dir}}/selfhost.log
    [ "$rc" -eq 0 ] || { echo "FAIL: the self-hosting boot exited $rc — full log in {{build_dir}}/selfhost.log" >&2; exit 1; }
    grep -aqF "guest_takes_the_host_head # SELFHOST-COMMIT $head" {{build_dir}}/selfhost.log ||
        { echo "FAIL: the guest did not build $head — see {{build_dir}}/selfhost.log" >&2; exit 1; }
    scripts/check_fs_image.sh --map "{{fs_image_selfhost}}"
    guest="{{build_dir}}/guest"
    mkdir -p "$guest"
    for variant in dev tests; do
        scripts/export_fs_file.sh "src/slopos/builddir/kernel-$variant.elf" \
            "{{fs_image_selfhost}}" "$guest/kernel-$variant.elf"
        {{xtask}} elf --variant "$variant" "$guest/kernel-$variant.elf"
    done
    scripts/export_fs_file.sh src/slopos/builddir/initramfs-tests.cpio "{{fs_image_selfhost}}" "$guest/initramfs-tests.cpio"
    just test-elf "ELF=$guest/kernel-tests.elf" "BASE=$guest/initramfs-tests.cpio"

# The self-hosting build as a benchmark: the guest half of test-selfhost, with
# prof=on. No clean-tree check, so it runs on an uncommitted kernel; the guest
# builds HEAD. The libc.so the boot ran is kept beside the log: user ticks
# symbolize against the objects that took them.
[doc("Benchmark the guest's loop: boot the optimized tests kernel on the self-hosting root with prof=on, build the dev and tests kernels from clean, grade them with `just precommit`, and summarize where the time went (builddir/bench-selfhost.log)")]
bench-selfhost: (_host "bench-selfhost") (_need "bench-selfhost") _build-run-tests
    #!/usr/bin/env bash
    set -euo pipefail
    [ -f "{{toolchain_image}}/slopos-toolchain.pkg" ] || { echo "FAIL: no toolchain image at {{toolchain_image}} — run just toolchain" >&2; exit 1; }
    just _fs-image-selfhost
    KERNEL_RELEASE=1 TEST_CMDLINE="{{dev_test_cmdline}} {{dev_watchdog}} ${BENCH_PROF-prof=on} {{test_cmdline_extra}} tests.run=*install_toolchain*,*selfhost*" just _iso-tests
    cp {{build_dir}}/libc.so {{build_dir}}/bench-libc.so
    rc=0
    push="$PWD/{{build_dir}}/bench-push.git"
    rm -rf "$push"
    GIT_PUSH_REPO="$push" QEMU_MEM="${QEMU_MEM:-{{dev_qemu_mem}}}" \
        {{build_dir}}/run_tests --no-build --iso "{{iso_tests}}" --fs-image "{{fs_image_selfhost}}" \
        --timeout-secs "${SELFHOST_TIMEOUT_SECS:-28800}" --silence-secs 0 --raw --no-color > {{build_dir}}/bench-selfhost.log 2>&1 || rc=$?
    [ "$rc" -eq 0 ] || { tail -n 30 {{build_dir}}/bench-selfhost.log; echo "FAIL: the benchmark boot exited $rc — full log in {{build_dir}}/bench-selfhost.log" >&2; exit 1; }
    python3 scripts/prof_report.py {{build_dir}}/bench-selfhost.log --libc {{build_dir}}/bench-libc.so --lib-dir {{toolchain_install}}/lib

# `remoted` on a SlopOS machine dials scripts/remote.py's broker on this host;
# the CLI reaches the broker over a unix socket. A machine is paired by the
# base it boots, which carries the broker's CA, token and address where no
# program can rewrite them.
remote_pairing   := build_dir / "remote-pairing"
initramfs_remote := build_dir / "initramfs-remote.cpio"

[positional-arguments]
[doc("Drive the paired SlopOS machine through the broker: just remote status | wait [--tag T] | run -- ARGV | sh CMDLINE | push LOCAL REMOTE | pull REMOTE LOCAL | klog [--follow] | install (scripts/remote.py --help)")]
remote *ARGS: (_host "remote")
    scripts/remote.py "$@"

# The shipped base paired with this host's broker, apart from
# builddir/initramfs.cpio, which every other image packs and which so never
# carries a token. ARGS go to `remote.py provision`; none pairs with the
# broker the last pairing named.
[positional-arguments]
_initramfs-remote *ARGS: (_host "_initramfs-remote") _build-userland _base-recipes
    #!/usr/bin/env bash
    set -euo pipefail
    scripts/remote.py provision {{remote_pairing}} "$@"
    COREUTILS_LINKS="{{coreutils_tools}}" {{base_recipe_env}} REMOTE_PAIRING_DIR={{remote_pairing}} \
        scripts/build_initramfs.sh "{{initramfs_remote}}" "{{build_dir}}" {{userland_bins}}
    chmod 600 "{{initramfs_remote}}"

[positional-arguments]
[doc("Run the broker remoted dials, on this host's LAN address (REMOTE_HOST) and port 7330 (REMOTE_PORT), offering the release kernel and a base paired with it (builddir/initramfs-remote.cpio) as bootstrap downloads; prints how to boot them on the machine and, with ufw active, the rule to add")]
remote-serve *ARGS: (_host "remote-serve") (_need "remote-serve") (_kernel "release")
    #!/usr/bin/env bash
    set -euo pipefail
    port="${REMOTE_PORT:-7330}"
    if [ -n "${REMOTE_HOST:-}" ]; then pair=(--broker "$REMOTE_HOST:$port"); else pair=(--port "$port"); fi
    just _initramfs-remote "${pair[@]}"
    scripts/remote.py serve --port "$port" --offer kernel={{build_dir}}/kernel-release.elf \
        --offer base={{initramfs_remote}} "$@"

[positional-arguments]
[doc("Build a base paired with the broker under a fresh SLOPOS_BUILD_TAG and try it on the paired machine with bootctl base try, which runs it at once when its kernel serves it, and keep it once its agent answers from it; when the release kernel differs from the one running, build it under the tag too and hand it over beside the base: a base the running kernel does not serve goes to the disk with it, and otherwise it goes into the spare slot alone; either way boot it once and wait for it to come back with that tag; --commit then makes it the default")]
remote-install *ARGS: (_host "remote-install") (_need "remote-install")
    #!/usr/bin/env bash
    set -euo pipefail
    tag="remote-$(date -u +%Y%m%dT%H%M%SZ)-$(scripts/build_tag.sh)"
    SLOPOS_BUILD_TAG="$tag" just _initramfs-remote
    # What the kernel is, built with no tag in the shared target directory;
    # the tagged one, built only when that differs from the running kernel,
    # gets a directory of its own so the tag never rebuilds the shared one.
    SLOPOS_BUILD_TAG= just _kernel release
    identity="$(sha256sum {{build_dir}}/kernel-release.elf | cut -d' ' -f1)"
    kernel=()
    case "$(scripts/remote.py kernel-changed --identity "$identity" | tail -n 1)" in
    changed)
        BUILD_DIR="{{build_dir}}/remote-kernel" SLOPOS_BUILD_TAG="$tag" just _kernel release
        kernel=(--kernel "{{build_dir}}/remote-kernel/kernel-release.elf" --identity "$identity")
        ;;
    same) ;;
    *) exit 1 ;;
    esac
    scripts/remote.py install --base {{initramfs_remote}} ${kernel[@]+"${kernel[@]}"} --tag "$tag" "$@"

# An installed machine as the bare-metal layout has it — a boot disk whose
# slots boot a base paired with a broker on this host's loopback, which SLIRP
# shows the guest as 10.0.2.2, and a root partition carrying a pairing with
# another broker at /etc/remote: a pairing on the writable root is never
# dialled. The kernel carries a build tag and is built in a target directory
# of its own, so the tag never rebuilds the shared one.
[doc("Remote-control check: boot an installed machine whose base is paired with a broker on this host and drive it through scripts/remote.py — wait for its build tag; run commands and check stdout, stderr, exit codes, cwd, env, stdin, a timeout and two at once; push a random 8 MiB file, pull it back byte-identical; read /dev/kmsg; find the base's pairing unwritable and a pairing planted on the root ignored; serve from two daemons; install a base that runs at once; install into the spare slot, reboot into it and commit it, keeping that base; power off with /bin/halt and require QEMU to exit")]
test-remote: (_host "test-remote") (_need "test-remote") _build-userland _base-recipes
    #!/usr/bin/env bash
    set -euo pipefail
    work="$PWD/{{build_dir}}/remote-e2e"
    tag=remote-e2e
    BUILD_DIR="{{build_dir}}/remote-e2e" SLOPOS_BUILD_TAG="$tag" just _kernel dev
    free_port() { python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
    port="${REMOTE_TEST_PORT:-$(free_port)}"
    decoy_port="$(free_port)"
    state="$work/state"
    # Per run: a broker left over from an aborted one keeps its own socket.
    sock="$work/broker.$$.sock"
    rm -rf "$state" "$work/decoy-state" "$work/pairing" "$work/planted" "$work/base.cpio" "$work/base-next.cpio" "$work/root.img" \
        "$work/root.img.host" "$work/boot-disk.img" "$work"/*.log "$work"/broker.*.sock
    remote() { timeout "${REMOTE_STEP_TIMEOUT:-180}" scripts/remote.py --state "$state" --socket "$sock" "$@"; }
    broker="" decoy="" qemu=""
    cleanup() {
        if [ -n "$qemu" ]; then
            kill -TERM -- "-$qemu" 2>/dev/null || true
            for _ in $(seq 20); do kill -0 "$qemu" 2>/dev/null || break; sleep 0.5; done
            kill -KILL -- "-$qemu" 2>/dev/null || true
        fi
        [ -z "$broker" ] || kill "$broker" 2>/dev/null || true
        [ -z "$decoy" ] || kill "$decoy" 2>/dev/null || true
        wait 2>/dev/null || true
    }
    trap cleanup EXIT
    fail() {
        echo "FAIL: $*" >&2
        echo "  broker log: $work/broker.log; serial log: $work/qemu.log" >&2
        exit 1
    }

    remote provision "$work/pairing" --broker "10.0.2.2:$port"
    for base in "$tag:base.cpio" "$tag-next:base-next.cpio"; do
        COREUTILS_LINKS="{{coreutils_tools}}" {{base_recipe_env}} SLOPOS_BUILD_TAG="${base%%:*}" REMOTE_PAIRING_DIR="$work/pairing" \
            scripts/build_initramfs.sh "$work/${base#*:}" "{{build_dir}}" {{userland_bins}}
    done
    # A pairing on the writable root, which any program may write, with a
    # broker of its own that must never hear from the machine.
    scripts/remote.py --state "$work/decoy-state" provision "$work/planted" --broker "10.0.2.2:$decoy_port"
    # Readable by the session, which the check runs as: a decoy keeps nothing.
    chmod -R a+rX "$work/planted"
    # Room for the kernel and base `install` pushes.
    FS_IMAGE_SIZE=256M VERITY=off PRESERVE_FS_IMAGE=0 FS_BASE=boot FS_HOST_TREES="$work/planted:/etc/remote" \
        scripts/build_fs_image.sh "$work/root.img" "{{build_dir}}"
    BOOTDISK_ROOT_IMAGE="$work/root.img" LIMINE_DIR={{limine_dir}} QEMU_FB_AUTO=0 \
        scripts/build_bootdisk.sh "$work/boot-disk.img" "$work/kernel-dev.elf" "$work/base.cpio" "tests=off roulette=skip"

    scripts/remote.py --state "$state" --socket "$sock" serve --bind 127.0.0.1 --port "$port" --advertise 10.0.2.2 \
        --offer base="$work/base.cpio" >"$work/broker.log" 2>&1 &
    broker=$!
    scripts/remote.py --state "$work/decoy-state" --socket "$work/decoy.$$.sock" serve --bind 127.0.0.1 \
        --port "$decoy_port" --advertise 10.0.2.2 >"$work/decoy.log" 2>&1 &
    decoy=$!
    for _ in $(seq 100); do [ -S "$sock" ] && [ -S "$work/decoy.$$.sock" ] && break; sleep 0.1; done
    [ -S "$sock" ] && kill -0 "$broker" 2>/dev/null || fail "the broker did not come up: $(cat "$work/broker.log")"
    [ -S "$work/decoy.$$.sock" ] || fail "the decoy broker did not come up: $(cat "$work/decoy.log")"
    # setsid and timeout: the launcher and QEMU under it, in the foreground
    # of `interactive` mode, are one group to end. `bootctl base install`
    # holds the base three times over.
    setsid timeout "${REMOTE_TEST_TIMEOUT_SECS:-900}" \
        just _qemu-boot interactive 0 "$work/boot-disk.img" "$work/root.img" BOOT_DISK_IMG="$work/boot-disk.img" \
        QEMU_NO_ROOT_DISK=1 QEMU_ALLOW_REBOOT=1 QEMU_MEM=1G >"$work/qemu.log" 2>&1 &
    qemu=$!

    echo "── wait for the agent and its build tag ──"
    remote wait --tag "$tag" --timeout 300 --json >"$work/agent.json" || fail "no agent reported build tag $tag"
    python3 - "$work/agent.json" "$tag" <<'EOF'
    import json, sys
    agent = json.load(open(sys.argv[1]))
    assert agent["tag"] == sys.argv[2] and sys.argv[2] in agent["version"], agent
    assert agent["base_tag"] == sys.argv[2], agent
    assert len(agent["boot"]) == 32 and agent["host"] and agent["uptime_s"] >= 0, agent
    print(f"agent: boot {agent['boot']} {agent['version']}, up {agent['uptime_s']} s")
    EOF

    echo "── run: stdout, stderr, exit codes ──"
    rc=0; remote sh 'echo out; echo err >&2; exit 3' >"$work/out" 2>"$work/err" || rc=$?
    [ "$rc" = 3 ] && [ "$(cat "$work/out")" = out ] && [ "$(cat "$work/err")" = err ] ||
        fail "sh: exit $rc, stdout '$(cat "$work/out")', stderr '$(cat "$work/err")'; want 3, 'out', 'err'"
    rc=0; remote run -- /bin/shell -c 'echo out; echo err >&2; exit 3' >"$work/out" 2>"$work/err" || rc=$?
    [ "$rc" = 3 ] && [ "$(cat "$work/out")" = out ] && [ "$(cat "$work/err")" = err ] ||
        fail "run: exit $rc, stdout '$(cat "$work/out")', stderr '$(cat "$work/err")'; want 3, 'out', 'err'"
    [ "$(remote run --cwd /etc -- pwd)" = /etc ] || fail "run --cwd /etc did not run in /etc"
    remote run --env SLOPOS_E2E=yes -- env >"$work/env"
    grep -qx 'SLOPOS_E2E=yes' "$work/env" && grep -qx 'PATH=/bin:/sbin:/opt/bin' "$work/env" ||
        fail "the child's environment: $(tr '\n' ' ' <"$work/env")"
    [ "$(printf 'piped stdin' | remote run --stdin -- cat)" = 'piped stdin' ] || fail "stdin did not reach the child"
    rc=0; remote run -- /bin/no-such-program 2>"$work/err" || rc=$?
    [ "$rc" != 0 ] && grep -q no-such-program "$work/err" || fail "a missing program: exit $rc, $(cat "$work/err")"
    start=$SECONDS; rc=0; remote run --timeout 2 -- sleep 60 2>/dev/null || rc=$?
    [ "$rc" = 124 ] && [ $((SECONDS - start)) -lt 30 ] || fail "run --timeout 2 -- sleep 60: exit $rc after $((SECONDS - start)) s"
    remote run -- sleep 6 & slow=$!
    sleep 1
    start=$SECONDS
    [ "$(remote run -- echo concurrent)" = concurrent ] || fail "a second command beside a running one"
    [ $((SECONDS - start)) -lt 5 ] || fail "a second command waited for the first ($((SECONDS - start)) s)"
    wait "$slow" || fail "the first of two concurrent commands failed"

    echo "── push and pull 8 MiB ──"
    head -c 8388608 /dev/urandom >"$work/payload.bin"
    remote push "$work/payload.bin" /home/user/payload.bin
    remote pull /home/user/payload.bin "$work/payload.back"
    cmp "$work/payload.bin" "$work/payload.back" || fail "the pulled file differs from the pushed one"
    want="$(sha256sum "$work/payload.bin" | cut -d' ' -f1)"
    remote run -- sha256sum /home/user/payload.bin | grep -q "^$want" || fail "the guest's sha256sum disagrees"

    echo "── kernel log ──"
    remote klog >"$work/klog.txt"
    [ "$(wc -c <"$work/klog.txt")" -gt 1000 ] || fail "/dev/kmsg read $(wc -c <"$work/klog.txt") bytes"

    echo "── the pairing is the base's ──"
    remote run -- cat /usr/share/slopos/remote/remote.conf | grep -qx "broker = 10.0.2.2:$port" ||
        fail "the base does not carry the pairing"
    rc=0; remote sh 'echo "broker = 10.0.2.2:1" > /usr/share/slopos/remote/remote.conf' 2>/dev/null || rc=$?
    [ "$rc" != 0 ] || fail "a program rewrote the base's remote.conf"
    remote run -- cat /usr/share/slopos/remote/remote.conf | grep -qx "broker = 10.0.2.2:$port" ||
        fail "the base's remote.conf changed"
    remote run -- cat /etc/remote/remote.conf | grep -qx "broker = 10.0.2.2:$decoy_port" ||
        fail "the decoy pairing was not planted on the root"
    rc=0; remote run -- remoted "10.0.2.2:$decoy_port" >/dev/null 2>&1 || rc=$?
    [ "$rc" != 0 ] || fail "remoted took a broker from its command line"
    # A second daemon, from the same base pairing: the broker prefers the
    # newer boot id.
    first="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["boot"])' "$work/agent.json")"
    remote sh 'remoted >/dev/null 2>&1 &'
    for _ in $(seq 30); do
        [ "$(remote status --json | python3 -c 'import json, sys; print(len(json.load(sys.stdin)))')" = 2 ] && break
        sleep 1
    done
    remote status --json >"$work/agents.json"
    python3 - "$work/agents.json" "$first" <<'EOF'
    import json, sys
    agents = json.load(open(sys.argv[1]))
    assert len(agents) == 2 and agents[1]["boot"] == sys.argv[2], agents
    print(f"agents: {agents[0]['boot']} (started just now), {agents[1]['boot']}")
    EOF
    [ "$(remote run -- echo via-second)" = via-second ] || fail "a command through the second daemon"

    echo "── a base tried, running at once, then kept ──"
    # A fresh boot disk names no default; an installed machine's does.
    remote run -- bootctl set-default slopos-a
    REMOTE_STEP_TIMEOUT=600 remote install --base "$work/base-next.cpio" \
        >"$work/install-base.log" 2>&1 || fail "base install: $(tail -n 5 "$work/install-base.log")"
    grep -q '^base tried: .*the system runs it now' "$work/install-base.log" ||
        fail "the base did not run at once; see $work/install-base.log"
    grep -q '^base committed: ' "$work/install-base.log" ||
        fail "the base that answered was not kept; see $work/install-base.log"
    grep -q "^base current: .*, build tag $tag-next, .*, running\$" "$work/install-base.log" &&
        grep -q "^base previous: .*, build tag $tag, " "$work/install-base.log" ||
        fail "the commit did not make the tried base current and keep the one that ran; see $work/install-base.log"
    [ "$(remote run -- cat /usr/share/slopos/build-tag)" = "$tag-next" ] || fail "the base that runs is not $tag-next"
    remote klog >"$work/klog-base.txt"
    grep -q 'BASE: generation 2 is the base' "$work/klog-base.txt" ||
        fail "the base was not activated live in the boot that installed it"
    sed 's/^/  /' "$work/install-base.log"

    echo "── install into the spare slot, reboot into it, commit it ──"
    REMOTE_STEP_TIMEOUT=600 remote install --kernel "$work/kernel-dev.elf" --tag "$tag" --commit \
        >"$work/install.log" 2>&1 || fail "install: $(tail -n 5 "$work/install.log")"
    grep -q '^installed slot b (entry slopos-b)' "$work/install.log" && grep -qx 'booted: slopos-b' "$work/install.log" &&
        grep -qx 'default: slopos-b' "$work/install.log" || fail "install did not boot and commit slopos-b; see $work/install.log"
    grep -q "^base current: .*, build tag $tag-next, .*, running\$" "$work/install.log" ||
        fail "the reboot did not keep the base installed live; see $work/install.log"
    sed 's/^/  /' "$work/install.log"

    echo "── power off ──"
    remote run -- /bin/halt >/dev/null 2>&1 || true
    for _ in $(seq 120); do
        kill -0 "$qemu" 2>/dev/null || break
        sleep 1
    done
    kill -0 "$qemu" 2>/dev/null && fail "QEMU still running 120 s after /bin/halt"
    rc=0; wait "$qemu" || rc=$?
    qemu=""
    [ "$rc" != 124 ] || fail "QEMU hit its ${REMOTE_TEST_TIMEOUT_SECS:-900} s budget instead of powering off"
    [ "$rc" = 0 ] || fail "QEMU exited $rc"
    if grep -q "agent .* up\|refused the agent\|TLS handshake" "$work/decoy.log"; then
        fail "the machine dialled the broker planted under /etc/remote: $(cat "$work/decoy.log")"
    fi
    echo "test-remote: identity, commands, files, kernel log, the sealed pairing, install and power-off all held"

# /tmp is memory on SlopOS, and some of these tests write disk images: there
# they take the root's /var/tmp.
[doc("Run host-side unit tests: abi, gfx, font, keymap-core, terminal-core, shell-core, editor-core, shooter-core, net-core, nvme-core, rtl8168-core, usb-core, hid-core, cpufreq-core, reclaim-core, ext4-core, verity-core, http-core, remote-core, installer-core, priv-core, fat-core, boot-core, accounts-core, package-core, tls-core, chrome-core, fate-core, splash-core, theme-core, settings-core, settings-app, slibc-core, kallsyms, initramfs, package, icons, the gates of tools/xtask and, on Linux and macOS, tools/run_tests, plus the slopos-ostd suite natively (same tests KernMiri interprets, seconds instead of minutes — catches assertion drift early; UB detection still needs `just check-miri`)")]
test-host: (_need "test-host")
    {{ if os() == "slopos" { "TMPDIR=/var/tmp " } else { "" } }}{{host_cargo}} test -p slopos-abi -p slopos-gfx -p slopos-font -p slopos-keymap-core -p slopos-terminal-core -p slopos-shell-core -p slopos-editor-core -p slopos-shooter-core -p slopos-net-core -p slopos-nvme-core -p slopos-rtl8168-core -p slopos-usb-core -p slopos-hid-core -p slopos-cpufreq-core -p slopos-reclaim-core -p slopos-ext4-core -p slopos-verity-core -p slopos-http-core -p slopos-remote-core -p slopos-installer-core -p slopos-priv-core -p slopos-fat-core -p slopos-boot-core -p slopos-accounts-core -p slopos-settings-core -p slopos-settings-app -p slopos-package-core -p slopos-tls-core -p slopos-chrome-core -p slopos-fate-core -p slopos-splash-core -p slopos-theme-core -p slopos-slibc-core -p slopos-ostd -p slopos-kallsyms -p slopos-initramfs -p slopos-package -p slopos-icons -p slopos-xtask
    {{ if os() == "slopos" { "" } else { "just check-tests-host" } }}

[doc("Run the Go test runner's own unit tests and its log gates' (host-side, no QEMU)")]
check-tests-host: (_host "check-tests-host")
    cd tools/run_tests && go vet ./... && go test ./...

[doc("Hold an image a boot wrote to e2fsck -fn and to being at rest: clean, no journal to replay; the tests image, or any with --map, also to the ownership map")]
check-fs-image *ARGS: (_host "check-fs-image")
    scripts/check_fs_image.sh {{ARGS}}

# Every log gate over one or more raw captures (`run_tests --raw`), by default
# the suite capture `just ci-suite` writes. CI grades only the test list,
# lockdep and SMP placement; the quota and filesystem-cost ratchets are caps
# measured as maxima, so they are graded here, by hand, before a commit.
[doc("Grade boot captures with every log gate: the tracked test list, lockdep, SMP placement, quota headroom and filesystem cost. Defaults to builddir/ci-test.log")]
check-capture *LOGS: _build-run-tests
    #!/usr/bin/env bash
    set -euo pipefail
    logs=({{LOGS}})
    [ "${#logs[@]}" -gt 0 ] || logs=({{build_dir}}/ci-test.log)
    args=()
    for log in "${logs[@]}"; do
        [ -f "$log" ] || { echo "check-capture: no capture at $log — run \`just ci-suite\` first" >&2; exit 2; }
        args+=(--log "$log")
    done
    {{build_dir}}/run_tests gate tests lockdep sched quota fsperf "${args[@]}"

# Two passes: `TaskOwnCell::get_ptr` hands out `*mut T` rather than `&mut T` so
# two witnesses for one task may hold live pointers into the same field, and
# whether that is legal is a raw-pointer retagging question — exactly where
# Stacked and Tree Borrows differ.
#
# Four processes, because Miri interprets every thread of a process on one core:
# libtest's thread pool buys nothing here, so two invocations back to back leave
# the machine idle. cargo serialises the four builds on the target-directory
# lock and releases it before running the tests, so they share one target dir.
# `cargo miri nextest run` shards per *test* instead, which is measurably worse:
# a Miri process costs about a second to start and there are 643 of them.
#
# Naming targets excludes the doctests. OSTD's are `ignore` or `compile_fail` —
# claims about the compiler, not about the machine — and `just test-host` runs
# them.
[doc("Run slopos-ostd unit + integration tests under Miri to detect UB in the OSTD critical path, under both Stacked and Tree Borrows. See tools/kernmiri/README.md.")]
check-miri:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p {{build_dir}}
    rustup component list --installed --toolchain {{rust_channel}} 2>/dev/null | grep -q '^miri' \
        || rustup component add miri --toolchain {{rust_channel}}
    {{host_cargo}} miri setup
    pids=(); tags=()
    for model in stacked tree; do
        flags="-Zmiri-ignore-leaks"
        if [ "$model" = tree ]; then
            flags="$flags -Zmiri-tree-borrows"
        fi
        for shard in lib tests; do
            if [ "$shard" = lib ]; then
                sel=(--lib)
            else
                sel=(--test '*')
            fi
            tag="$model-$shard"
            MIRIFLAGS="$flags" {{host_cargo}} miri test -p slopos-ostd \
                "${sel[@]}" --no-fail-fast \
                >"{{build_dir}}/kernmiri-$tag.log" 2>&1 &
            pids+=($!); tags+=("$tag")
        done
    done
    rc=0
    for i in "${!pids[@]}"; do
        if wait "${pids[$i]}"; then
            echo "── KernMiri ${tags[$i]}: ok ──"
        else
            echo "── KernMiri ${tags[$i]}: FAILED ({{build_dir}}/kernmiri-${tags[$i]}.log) ──" >&2
            sed -n '/^failures:/,$p' "{{build_dir}}/kernmiri-${tags[$i]}.log" >&2
            rc=1
        fi
    done
    exit "$rc"

[doc("Print the TCB ratio: unsafe lines in slopos-ostd and the TCB annexes / total kernel Rust LoC (the gates hold it to <= 1.0%)")]
tcb-ratio:
    {{xtask}} lint tcb-ratio

[doc("Download + pin the Verus toolchain (verification/verus.toml) under third_party/verus")]
ensure-verus: (_need "ensure-verus")
    scripts/ensure_verus.sh >/dev/null

[doc("Materialise third_party/vendor: every crates.io package the workspace and -Zbuild-std compile, pinned by the two lockfiles")]
vendor:
    scripts/make_vendor.sh

[doc("Hold the tree to building with no registry: the vendored directory against both lockfiles, then a kernel and userland check from an empty CARGO_HOME, offline")]
check-offline-build: vendor
    scripts/check_offline_build.sh --require

[doc("Materialise the pinned rustc source tree with the SlopOS target patch under third_party/slopos-rustc-src (fetches 265 MB)")]
rustc-src: (_host "rustc-src") (_need "rustc-src")
    scripts/make_rustc_src.sh

[doc("Cross-build the Rust toolchain that runs on SlopOS. Hours of CPU; `just check-bootstrap-config` is the affordable half. `--pgo` builds it as a Rust release is (ThinLTO, one codegen unit, PGO with the profiles `just toolchain-profile` gathers, made first when missing or stale).")]
toolchain *ARGS: (_host "toolchain") (_need "toolchain")
    scripts/bootstrap_slopos_toolchain.sh {{ARGS}}

[doc("Gather the PGO profiles for `just toolchain` from an instrumented Linux-hosted build of the same compiler running the kernel build (builddir/slopos-pgo). `--optimized-host` also builds that compiler with them, for timing a host kernel build; `--force` regenerates.")]
toolchain-profile *ARGS: (_host "toolchain-profile") (_need "toolchain-profile")
    scripts/make_toolchain_profile.sh {{ARGS}}

[doc("Build the recipes under toolchain/recipes/ (zlib, nghttp2, Mbed TLS, OpenSSL, curl, libssh2, libgit2, git, OpenSSH, and the programs the guest's builds run) for SlopOS from their pinned tarballs into builddir/slopos-recipes/prefix; names build only those and what they depend on")]
recipes *NAMES: (_host "recipes") (_need "recipes") _build-userland-tests
    BUILD_DIR={{build_dir}} scripts/build_recipes.sh {{NAMES}}

[doc("Hold the cross-build plan and the compiler wrapper to the toolchain they claim to produce. Needs `just rustc-src` and a tests userland build first.")]
check-bootstrap-config:
    scripts/check_bootstrap_config.sh --require

[doc("Hold the built-in x86_64-unknown-slopos target to targets/x86_64-unknown-slopos.json and to rustc's own consistency test. Needs `just rustc-src` first.")]
check-rustc-target:
    scripts/check_rustc_target.sh --require

[doc("Materialise the pinned llvm-project sources with the SlopOS port applied under third_party/llvm-project-<version>.src (1.5 GB on disk)")]
llvm-src: (_host "llvm-src") (_need "llvm-src")
    scripts/make_slopos_llvm_src.sh

[doc("Compile LLVM's Support library for x86_64-unknown-slopos. Needs `just llvm-src` and a tests userland build first.")]
check-llvm-port:
    scripts/check_llvm_port.sh --require

[doc("Hold the port's clang driver to the link line build_userland.sh writes by hand. Needs `just llvm-src` first.")]
check-clang-driver:
    scripts/check_clang_driver.sh --require

[doc("Machine-check the OSTD critical-path proofs under verification/proofs/ on the pinned Verus toolchain. Pass a proof stem to verify one file.")]
verify FILTER='': (_need "verify")
    scripts/verify.sh "{{FILTER}}"

[doc("Hold the private call surface (abi's private calls and the Linux calls the kernel answers) to BASE_INTERFACE; --record appends the next ledger row, --print writes the surface")]
base-interface *FLAGS:
    {{xtask}} base-interface {{FLAGS}}

# The layouts are dumped by the clang scripts/cxx_host_tools.sh resolves: the
# host's, or SlopOS's own.
[doc("Hold this build's libc.so exports and slibc/include's record layouts to only growing (scripts/gates/libc/); --record adds what is new and refuses a removal or change (requires a prior userland build)")]
libc-exports *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    tools="$(scripts/cxx_host_tools.sh)"
    eval "$tools"
    CLANG="$CLANG" {{xtask}} libc-exports {{FLAGS}} "{{build_dir}}/libc.so"

[doc("Run the gates over the tree and the dev kernel, on either system: the base interface, every source gate (`xtask lint`) and the dev kernel's ELF gates (requires a prior `just build-kernel-only` or `just build dev`)")]
check-gates: base-interface
    {{xtask}} lint
    {{xtask}} elf --variant dev {{build_dir}}/kernel-dev.elf stack-sizes softfloat registry-sections stack-rewind authority

# Single source of truth for the gate list: CI calls this recipe rather than
# duplicating it inline. The Rust and Go gates' own fixtures run under
# `just test-host`; the toolchain and image gates that stay shell scripts read
# the host's tools and carry a `--self-test`, run first, since a gate whose
# patterns have rotted produces output nobody can trust.
[doc("Run every framekernel gate — check-gates, then the host's toolchain, pin and image-tool gates — no fmt, clippy, KernMiri or Verus (requires a prior `just build`)")]
check-framekernel-gates: (_host "check-framekernel-gates") (_need "check-framekernel-gates") check-gates
    scripts/check_fs_image.sh --self-test
    scripts/check_fs_replay.sh --self-test
    python3 scripts/fs_tree.py --self-test
    python3 scripts/gen_verity.py --self-test
    scripts/check_toolchain_pin.sh --self-test
    scripts/check_rustc_target.sh --self-test
    scripts/check_cxx_pin.sh --self-test
    scripts/check_llvm_port.sh --self-test
    scripts/check_clang_driver.sh --self-test
    scripts/check_bootstrap_config.sh --self-test
    scripts/check_recipes.sh --self-test
    scripts/check_libc_license.sh --self-test
    scripts/check_codegen_backend.sh --self-test
    scripts/check_linker_script.sh --self-test
    scripts/check_offline_build.sh --self-test
    scripts/check_vendor_pin.sh
    scripts/check_offline_build.sh --pins-only
    scripts/check_toolchain_pin.sh
    scripts/check_rustc_target.sh
    scripts/check_cxx_pin.sh
    scripts/check_llvm_port.sh
    scripts/check_clang_driver.sh
    scripts/check_bootstrap_config.sh
    scripts/check_recipes.sh
    scripts/check_libc_license.sh
    just check-toolchain-coverage

[doc("Hold every codegen backend and linker to what targets/x86_64-slos.json and link.ld need. `llvm`/`lld` are the shipping pair; `cranelift`/`wild` skip when not installed.")]
check-toolchain-coverage:
    scripts/check_codegen_backend.sh --backend llvm
    scripts/check_codegen_backend.sh --backend cranelift
    scripts/check_linker_script.sh --linker lld
    scripts/check_linker_script.sh --linker wild

[doc("Clippy over every target the tree builds — the host crates, the kernel's crate graph, the userland — each with its build's own flags; name `host`, `kernel` or `userland` to run one")]
clippy *TARGETS: (_need "clippy")
    {{ensure_toolchain}}
    {{xtask}} clippy {{TARGETS}}

[doc("Run every framekernel-discipline gate: the toolchain pins, every source and dev-kernel ELF gate, clippy, fmt, KernMiri and Verus (requires a prior `just build`)")]
check-framekernel: check-framekernel-gates clippy
    {{host_cargo}} fmt --all -- --check
    just check-miri
    just verify

# What CI runs, lane by lane. Each job in .github/workflows/ci.yml is one of
# these recipes after the shared setup, so a lane reproduces here with the
# command CI ran, and `just ci` runs them all. CI_RUSTC_WRAPPER (sccache in CI)
# wraps the build steps only: a gate that asks what a compiler does must get a
# fresh answer, not a cached one.
[doc("Every CI lane on this machine, in CI's order: what a green CI run proves, reproduced locally. The toolchain lane fetches ~2 GB of pinned sources")]
ci: (_need "ci") ci-gates ci-candidates ci-suite ci-toolchain check-miri verify

# The lane a SlopOS machine runs before a commit, and the same command on the
# host. `just ci` adds what needs the host: the suite under QEMU, the
# toolchain and image gates, KernMiri and Verus.
[doc("Before a commit, on either system: formatting, the host crates' tests, clippy over every target, the dev system built, and every gate over the tree and that build, the base interface and libc.so's growth among them")]
precommit: (_need "precommit") fmt test-host clippy (build "dev") check-gates libc-exports

[doc("CI's gates lane: formatting, the host tests, clippy, the dev kernel and every framekernel gate, the offline build, and the release kernel with its gates")]
ci-gates: (_need "ci-gates")
    just fmt
    just test-host
    just clippy
    RUSTC_WRAPPER="${CI_RUSTC_WRAPPER:-}" just build-kernel-only
    just check-framekernel-gates
    just check-offline-build
    RUSTC_WRAPPER="${CI_RUSTC_WRAPPER:-}" KERNEL_RELEASE=1 just build-kernel-only
    {{xtask}} elf --variant release {{build_dir}}/kernel-release.elf authority

# Installs into builddir/candidates rather than ~/.cargo/bin, so the gates lane
# grades the shipping pair with neither candidate on PATH.
[doc("CI's candidate-toolchain lane: hold the cranelift backend and the pinned wild linker to what the kernel needs, installing either when absent (`--require` on wild: a skip would mean CI stopped asking)")]
ci-candidates:
    #!/usr/bin/env bash
    set -euo pipefail
    rustup component add rustc-codegen-cranelift-preview --toolchain {{rust_channel}} ||
        echo "ci-candidates: cranelift is not published for {{rust_channel}} — its gate reports skipped" >&2
    root="$PWD/{{build_dir}}/candidates"
    [ -x "$root/bin/wild" ] || {{host_cargo}} install --locked wild-linker --version 0.10.0 --root "$root"
    PATH="$root/bin:$PATH" scripts/check_codegen_backend.sh --backend cranelift
    PATH="$root/bin:$PATH" scripts/check_linker_script.sh --linker wild --require

# One build of the tests system serves the suite and every boot check. A
# check runs whatever failed before it, so one red check does not hide the
# rest. `--raw` because the progress renderer leaves klog out of a green run,
# and the log gates read the LOCKDEP/SCHEDCPU lines in it.
[doc("CI's suite lane: the tests system booted once, its capture (builddir/ci-test.log) held to the test list, lockdep and SMP gates, its image to e2fsck and the ownership map, the tests kernel to the authority gate; then test-persist, test-rude-exit, test-usb and test-toolchain. Fails at the end if any check did")]
ci-suite: (_host "ci-suite") (_need "ci-suite") _build-run-tests
    #!/usr/bin/env bash
    set -uo pipefail
    export RUSTC_WRAPPER="${CI_RUSTC_WRAPPER:-}"
    failed=()
    ok() { echo "── $* ──"; "$@" || failed+=("$*"); }
    ok bash -o pipefail -c "{{build_dir}}/run_tests --raw --no-color 2>&1 | tee {{build_dir}}/ci-test.log"
    ok {{build_dir}}/run_tests gate tests lockdep sched --log {{build_dir}}/ci-test.log
    ok just check-fs-image
    ok {{xtask}} elf --variant tests {{kernel_elf_tests}} authority
    ok just test-persist
    ok just test-rude-exit
    ok just test-usb
    ok just test-toolchain
    if [ "${#failed[@]}" -gt 0 ]; then
        printf 'ci-suite: failed: %s\n' "${failed[@]}" >&2
        exit 1
    fi

# A check runs whenever the inputs it reads were made, even if an unrelated
# check before it failed, so one red check does not hide the rest.
[doc("CI's toolchain lane: materialise the llvm-project and rustc sources, build the tests userland, then every check of the port; the lane fails at the end if any step did")]
ci-toolchain: (_host "ci-toolchain") (_need "ci-toolchain")
    #!/usr/bin/env bash
    set -uo pipefail
    failed=()
    ok() { echo "── $* ──"; "$@" || { failed+=("$*"); return 1; }; }
    llvm=0 userland=0 rustc=0
    ok scripts/make_slopos_llvm_src.sh && llvm=1
    ok env RUSTC_WRAPPER="${CI_RUSTC_WRAPPER:-}" just _build-userland-tests && userland=1
    ok scripts/make_rustc_src.sh && rustc=1
    if [ "$llvm" = 1 ]; then
        ok scripts/check_clang_driver.sh --self-test && ok scripts/check_clang_driver.sh --require
    fi
    if [ "$userland" = 1 ]; then
        ok scripts/check_cxx_pin.sh
        ok just libc-exports
        ok scripts/build_recipes.sh && ok scripts/check_recipes.sh
    fi
    if [ "$userland" = 1 ] && [ "$llvm" = 1 ]; then
        ok scripts/check_llvm_port.sh --self-test && ok scripts/check_llvm_port.sh --require
    fi
    if [ "$userland" = 1 ] && [ "$rustc" = 1 ]; then
        ok scripts/check_bootstrap_config.sh --self-test && ok scripts/check_bootstrap_config.sh --require
    fi
    if [ "$rustc" = 1 ]; then
        ok scripts/check_rustc_target.sh --self-test && ok scripts/check_rustc_target.sh --require
    fi
    if [ "${#failed[@]}" -gt 0 ]; then
        printf 'ci-toolchain: failed: %s\n' "${failed[@]}" >&2
        exit 1
    fi

[doc("Show detected QEMU framebuffer resolution")]
show-qemu-resolution: (_host "show-qemu-resolution")
    #!/usr/bin/env bash
    set -euo pipefail
    detected="$(QEMU_FB_WIDTH={{qemu_fb_width}} QEMU_FB_HEIGHT={{qemu_fb_height}} \
        QEMU_FB_AUTO_POLICY={{qemu_fb_auto_policy}} \
        QEMU_FB_AUTO_OUTPUT="{{qemu_fb_auto_output}}" \
        scripts/detect_qemu_resolution.sh)"
    w="${detected%% *}"
    h="${detected##* }"
    echo "Configured framebuffer mode: ${w} x ${h}"
    if [ "{{qemu_fb_auto}}" = "0" ]; then
        echo "Auto-detection disabled (QEMU_FB_AUTO=0)."
    fi

[doc("Check formatting")]
fmt: (_need "fmt")
    {{host_cargo}} fmt --all -- --check

[doc("Clean build artifacts")]
clean:
    #!/usr/bin/env bash
    set -euo pipefail
    # cargo refuses an explicit --target-dir with no CACHEDIR.TAG, and writes one
    # only for a directory it created itself.
    tag="{{cargo_target_dir}}/CACHEDIR.TAG"
    if [ -d "{{cargo_target_dir}}" ]; then
        rm -f "$tag"
        printf '%s\n' \
            'Signature: 8a477f597d28d172789f06886806bc55' \
            '# This file is a cache directory tag created by cargo.' \
            '# For information about cache directory tags see https://bford.info/cachedir/' \
            > "$tag"
    fi
    {{host_cargo}} clean --target-dir {{cargo_target_dir}}
    rm -f {{build_dir}}/kernel-*.elf
    rm -rf {{build_dir}}/gates/codegen-probe {{build_dir}}/gates/rustc-target-probe-* {{build_dir}}/gates/rustc-target-test {{build_dir}}/gates/llvm-port {{build_dir}}/gates/clang-driver {{build_dir}}/gates/bootstrap-config {{build_dir}}/gates/offline-build

[doc("Full clean including ISOs, images, and logs")]
distclean: clean
    rm -rf {{build_dir}} {{iso}} {{iso_tests}} {{log_file}}
    rm -f {{fs_image}} {{fs_image_tests}} {{initramfs}} {{initramfs_tests}}
    rm -rf third_party/llvm-project-*.src third_party/slopos-rustc-src third_party/vendor
