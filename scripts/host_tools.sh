#!/usr/bin/env bash
set -euo pipefail

# Hold this machine to the tools a recipe runs, before the recipe builds
# anything, and say in one report everything it lacks and the command that
# installs it here. scripts/host_tools.txt is the list.
#
# Usage: host_tools.sh need <recipe>            the tools the recipe's set names
#        host_tools.sh require <who> <tool>...  the tools a script is about to run
#        host_tools.sh doctor                   every tool, and what each recipe lacks
#        host_tools.sh packages <recipe>...     the packages of what those recipes lack
#        host_tools.sh hint <tool>...           the command that installs those tools
#        host_tools.sh has <tool>...            exit status only
#
# `need` and `require` exit 1 on a missing tool; a recipe or tool the table
# does not list is exit 2, since the table is then wrong and not the machine.
#
# One path on every system: the system only picks the column package names
# are read from, and HOST_TOOLS_SYSTEM overrides it.
#
# Bash 3.2 and, but for `uname`, builtins only: this runs before any other
# tool is known to be there, under macOS's /bin/bash and SlopOS's, which has
# no /dev/fd.

SELF="host_tools"
SCRIPT_DIR="${BASH_SOURCE[0]%/*}"
[ "$SCRIPT_DIR" != "${BASH_SOURCE[0]}" ] || SCRIPT_DIR=.
SCRIPT_DIR="$(cd "$SCRIPT_DIR" && pwd)"
TABLE="$SCRIPT_DIR/host_tools.txt"
# The Go that tools/run_tests builds with.
GO_MINOR_MIN=22

die() {
    echo "$SELF: $*" >&2
    exit 2
}

usage() {
    echo "usage: host_tools.sh need <recipe> | require <who> <tool>... | doctor | packages <recipe>... | hint <tool>... | has <tool>..." >&2
    exit 2
}

SYS_NAMES=()
SYS_INSTALL=()
TOOL_NAMES=()
TOOL_CELLS=()
TOOL_WHY=()
SET_NAMES=()
SET_MEMBERS=()
REC_SETS=()
REC_NAMES=()

load_table() {
    local kind rest name cells i
    [ -f "$TABLE" ] || die "missing scripts/host_tools.txt"
    while read -r kind rest || [ -n "$kind" ]; do
        case "$kind" in
            '' | '#'*) continue ;;
        esac
        set -f
        # shellcheck disable=SC2086
        set -- $rest
        set +f
        [ "$#" -ge 2 ] || die "scripts/host_tools.txt: '$kind $rest' is not a whole row"
        name="$1"
        shift
        case "$kind" in
            system)
                SYS_NAMES+=("$name")
                SYS_INSTALL+=("$*")
                ;;
            tool)
                [ "$#" -gt "${#SYS_NAMES[@]}" ] ||
                    die "scripts/host_tools.txt: tool $name takes a cell for each of the ${#SYS_NAMES[@]} systems, then what it is for"
                cells=""
                i=0
                while [ "$i" -lt "${#SYS_NAMES[@]}" ]; do
                    cells="$cells $1"
                    shift
                    i=$((i + 1))
                done
                TOOL_NAMES+=("$name")
                TOOL_CELLS+=("$cells")
                TOOL_WHY+=("$*")
                ;;
            set)
                SET_NAMES+=("$name")
                SET_MEMBERS+=("$*")
                ;;
            recipes)
                REC_SETS+=("$name")
                REC_NAMES+=(" $* ")
                ;;
            *) die "scripts/host_tools.txt: '$kind' is not a kind of row" ;;
        esac
    done <"$TABLE"
}

SYSTEM=""
SYSTEM_LABEL=""
SYS_I=-1

# A distribution is the column its os-release names, or the one it says it is
# like: CachyOS reads arch's, Ubuntu debian's.
detect_system() {
    local candidates="${HOST_TOOLS_SYSTEM:-}" key value id="" like="" candidate i
    if [ -z "$candidates" ]; then
        case "$(uname -s 2>/dev/null)" in
            Darwin) candidates=brew ;;
            SlopOS) candidates=slopos ;;
            *)
                if [ -r /etc/os-release ]; then
                    while IFS='=' read -r key value || [ -n "$key" ]; do
                        value="${value%[\"\']}"
                        value="${value#[\"\']}"
                        case "$key" in
                            ID) id="$value" ;;
                            ID_LIKE) like="$value" ;;
                        esac
                    done </etc/os-release
                fi
                candidates="$id $like"
                ;;
        esac
    fi
    for candidate in $candidates; do
        [ -n "$SYSTEM_LABEL" ] || SYSTEM_LABEL="$candidate"
        i=0
        while [ "$i" -lt "${#SYS_NAMES[@]}" ]; do
            if [ "${SYS_NAMES[$i]}" = "$candidate" ]; then
                SYSTEM="$candidate"
                SYSTEM_LABEL="$candidate"
                SYS_I=$i
                return 0
            fi
            i=$((i + 1))
        done
    done
    [ -n "$SYSTEM_LABEL" ] || SYSTEM_LABEL="this system"
}

TOOL_I=0
find_tool() {
    TOOL_I=0
    while [ "$TOOL_I" -lt "${#TOOL_NAMES[@]}" ]; do
        [ "${TOOL_NAMES[$TOOL_I]}" != "$1" ] || return 0
        TOOL_I=$((TOOL_I + 1))
    done
    die "$1 has no row in scripts/host_tools.txt"
}

CELL=""
cell_of() {
    find_tool "$1"
    CELL=""
    [ "$SYS_I" -ge 0 ] || return 0
    set -f
    # shellcheck disable=SC2086
    set -- ${TOOL_CELLS[$TOOL_I]}
    set +f
    shift "$SYS_I"
    CELL="$1"
}

TOOLS=""
expand() {
    local i=0 member depth="${2:-0}"
    [ "$depth" -lt 16 ] || die "scripts/host_tools.txt: set $1 includes itself"
    while [ "$i" -lt "${#SET_NAMES[@]}" ] && [ "${SET_NAMES[$i]}" != "$1" ]; do
        i=$((i + 1))
    done
    [ "$i" -lt "${#SET_NAMES[@]}" ] || die "scripts/host_tools.txt: no set $1"
    for member in ${SET_MEMBERS[$i]}; do
        case "$member" in
            +*) expand "${member#+}" $((depth + 1)) ;;
            *)
                cell_of "$member"
                [ "$CELL" != "~" ] || continue
                case " $TOOLS " in
                    *" $member "*) ;;
                    *) TOOLS="$TOOLS $member" ;;
                esac
                ;;
        esac
    done
}

expand_recipe() {
    local i=0
    while [ "$i" -lt "${#REC_NAMES[@]}" ]; do
        case "${REC_NAMES[$i]}" in
            *" $1 "*)
                expand "${REC_SETS[$i]}"
                return 0
                ;;
        esac
        i=$((i + 1))
    done
    die "no recipes row of scripts/host_tools.txt lists $1"
}

# Where a command on PATH is not the answer: a tool with an authority of its
# own, an override or a floor. NOTE says why an installed one does not do.
NOTE=""
probe() {
    local version major minor
    NOTE=""
    case "$1" in
        clang)
            if NOTE="$("$SCRIPT_DIR/cxx_host_tools.sh" 2>&1 >/dev/null)"; then
                NOTE=""
                return 0
            fi
            NOTE="${NOTE%%$'\n'*}"
            NOTE="${NOTE#cxx_host_tools: }"
            return 1
            ;;
        go)
            command -v go >/dev/null 2>&1 || return 1
            version="$(go version 2>/dev/null)" || return 1
            version="${version#go version go}"
            major="${version%%.*}"
            minor="${version#*.}"
            minor="${minor%%[!0-9]*}"
            case "$major$minor" in
                '' | *[!0-9]*) return 0 ;;
            esac
            if [ "$major" -eq 1 ] && [ "$minor" -lt "$GO_MINOR_MIN" ]; then
                NOTE="found go $major.$minor, older than 1.$GO_MINOR_MIN"
                return 1
            fi
            ;;
        # Homebrew keeps e2fsprogs off PATH; the image scripts add it there.
        mke2fs | debugfs | resize2fs | e2fsck | dumpe2fs)
            command -v "$1" >/dev/null 2>&1 ||
                [ -x "$(brew --prefix 2>/dev/null || echo /opt/homebrew)/opt/e2fsprogs/sbin/$1" ]
            ;;
        qemu-system-x86_64) command -v "${QEMU_BIN:-qemu-system-x86_64}" >/dev/null 2>&1 ;;
        # Debian keeps it off an unprivileged PATH; qemu_run.sh finds it there.
        sshd) command -v sshd >/dev/null 2>&1 || [ -x /usr/sbin/sshd ] ;;
        *) command -v "$1" >/dev/null 2>&1 ;;
    esac
}

FOUND=" "
LACKING=" "
NOTE_NAMES=()
NOTE_TEXTS=()

have() {
    case "$FOUND" in *" $1 "*) return 0 ;; esac
    case "$LACKING" in *" $1 "*) return 1 ;; esac
    find_tool "$1"
    if probe "$1"; then
        FOUND="$FOUND$1 "
        return 0
    fi
    LACKING="$LACKING$1 "
    NOTE_NAMES+=("$1")
    NOTE_TEXTS+=("$NOTE")
    return 1
}

note_of() {
    local i=0
    NOTE=""
    while [ "$i" -lt "${#NOTE_NAMES[@]}" ]; do
        if [ "${NOTE_NAMES[$i]}" = "$1" ]; then
            NOTE="${NOTE_TEXTS[$i]}"
            return 0
        fi
        i=$((i + 1))
    done
}

MISSING=""
missing_of() {
    local tool
    MISSING=""
    for tool in "$@"; do
        have "$tool" || MISSING="$MISSING $tool"
    done
}

list_tools() {
    local tool width=0
    for tool in "$@"; do
        [ "${#tool}" -le "$width" ] || width="${#tool}"
    done
    for tool in "$@"; do
        find_tool "$tool"
        note_of "$tool"
        printf '  %-*s  %s%s\n' "$width" "$tool" "${TOOL_WHY[$TOOL_I]}" "${NOTE:+ ($NOTE)}"
    done
}

PACKAGES=""
UNPACKAGED=""
packages_of() {
    local tool package
    PACKAGES=""
    UNPACKAGED=""
    for tool in "$@"; do
        cell_of "$tool"
        case "$CELL" in
            - | '~') UNPACKAGED="$UNPACKAGED $tool" ;;
            *)
                for package in ${CELL//,/ }; do
                    case " $PACKAGES " in
                        *" $package "*) ;;
                        *) PACKAGES="$PACKAGES $package" ;;
                    esac
                done
                ;;
        esac
    done
}

install_lines() {
    if [ "$SYS_I" -lt 0 ]; then
        echo "Install them with your package manager: scripts/host_tools.txt has no column for $SYSTEM_LABEL."
        return 0
    fi
    packages_of "$@"
    if [ -n "$PACKAGES" ]; then
        if [ "${SYS_INSTALL[$SYS_I]}" = "-" ]; then
            echo "Comes with:$PACKAGES"
        else
            echo "Install:  ${SYS_INSTALL[$SYS_I]}$PACKAGES"
        fi
    fi
    [ -z "$UNPACKAGED" ] || echo "No $SYSTEM package carries:$UNPACKAGED"
}

report() {
    local who="$1"
    shift
    if [ "$#" -eq 1 ]; then
        echo "$who: 1 host tool missing"
    else
        echo "$who: $# host tools missing"
    fi
    list_tools "$@"
    install_lines "$@"
}

cmd_need() {
    [ "$#" -eq 1 ] || usage
    expand_recipe "$1"
    # shellcheck disable=SC2086
    missing_of $TOOLS
    [ -n "$MISSING" ] || return 0
    {
        # shellcheck disable=SC2086
        report "just $1" $MISSING
        echo "Every recipe's tools: just doctor"
    } >&2
    exit 1
}

cmd_require() {
    [ "$#" -ge 2 ] || usage
    local who="$1"
    shift
    missing_of "$@"
    [ -n "$MISSING" ] || return 0
    # shellcheck disable=SC2086
    report "$who" $MISSING >&2
    exit 1
}

cmd_packages() {
    [ "$#" -ge 1 ] || usage
    local recipe tool
    [ "$SYS_I" -ge 0 ] || die "scripts/host_tools.txt has no column for $SYSTEM_LABEL"
    for recipe in "$@"; do
        expand_recipe "$recipe"
    done
    # shellcheck disable=SC2086
    missing_of $TOOLS
    # shellcheck disable=SC2086
    packages_of $MISSING
    for tool in $UNPACKAGED; do
        echo "$SELF: no $SYSTEM package carries $tool" >&2
    done
    echo "${PACKAGES# }"
}

cmd_doctor() {
    [ "$#" -eq 0 ] || usage
    local all="" count=0 lacking=0 i tool ready="ready  " blocked="blocked"
    if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
        ready=$'\033[32mready  \033[0m'
        blocked=$'\033[31mblocked\033[0m'
    fi
    for tool in "${TOOL_NAMES[@]}"; do
        cell_of "$tool"
        [ "$CELL" != "~" ] || continue
        all="$all $tool"
        count=$((count + 1))
    done
    # shellcheck disable=SC2086
    missing_of $all
    for tool in $MISSING; do
        lacking=$((lacking + 1))
    done
    echo "Host tools on $SYSTEM_LABEL: $((count - lacking)) of $count found"
    if [ -n "$MISSING" ]; then
        # shellcheck disable=SC2086
        list_tools $MISSING
        # shellcheck disable=SC2086
        install_lines $MISSING
    fi

    echo
    echo "Recipes"
    i=0
    while [ "$i" -lt "${#REC_SETS[@]}" ]; do
        TOOLS=""
        expand "${REC_SETS[$i]}"
        # shellcheck disable=SC2086
        missing_of $TOOLS
        tool="${REC_NAMES[$i]# }"
        if [ -z "$MISSING" ]; then
            echo "  $ready  ${tool% }"
        else
            echo "  $blocked  ${tool% }  (${MISSING# })"
        fi
        i=$((i + 1))
    done

    if have clang; then
        echo
        "$SCRIPT_DIR/cxx_host_tools.sh" --describe 2>&1
    fi
    if have qemu-system-x86_64; then
        if [ "$(uname -s 2>/dev/null)" = Linux ] && { [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; }; then
            echo "No access to /dev/kvm: the machine runs under TCG, many times slower."
        fi
        QEMU_BIN="${QEMU_BIN:-qemu-system-x86_64}"
        . "$SCRIPT_DIR/lib/qemu_probe.sh"
        if [ "${GPU:-virtio-vga}" != vga ] && ! gpu_device_usable "${GPU:-virtio-vga}"; then
            echo "$QEMU_BIN cannot instantiate ${GPU:-virtio-vga}: boots fall back to stdvga and the passive framebuffer."
        fi
    fi
}

[ "$#" -ge 1 ] || usage
load_table
detect_system
command="$1"
shift
case "$command" in
    need) cmd_need "$@" ;;
    require) cmd_require "$@" ;;
    doctor) cmd_doctor "$@" ;;
    packages) cmd_packages "$@" ;;
    hint) install_lines "$@" ;;
    has)
        missing_of "$@"
        [ -z "$MISSING" ]
        ;;
    *) usage ;;
esac
