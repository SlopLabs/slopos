# Sourced with QEMU_BIN set.

# True only if the named display device both EXISTS and INITIALIZES without
# crashing. A grep of `-device help` is not enough: a virtio-gpu PCI module
# installed without its base `virtio-gpu-device` module is listed but segfaults
# at instance_init (the child type is unregistered). Spin up a paused throwaway
# VM (`-S` halts before guest code, after device realize) and check it survives.
gpu_device_usable() {
    local dev="$1"
    "$QEMU_BIN" -device help 2>/dev/null | grep -q "\"$dev\"" || return 1
    "$QEMU_BIN" -machine q35 -nodefaults -no-user-config -display none \
        -serial null -S -device "$dev" >/dev/null 2>&1 &
    local pid=$!
    sleep 0.5
    if kill -0 "$pid" 2>/dev/null; then
        kill "$pid" 2>/dev/null
        wait "$pid" 2>/dev/null
        return 0
    fi
    wait "$pid" 2>/dev/null
    return 1
}
