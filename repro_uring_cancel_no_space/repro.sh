#!/bin/bash
# Build and run the guest reproducer for lost ASYNC_CANCEL on NoSpace during
# UringReactor cancellation / drop.
#
# Usage:
#   ./repro.sh build
#   ./repro.sh run [path/to/crosvm]
#   ./repro.sh baseline [path/to/crosvm]

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
kver=${KVER:-$(uname -r)}
kerneldir=${KERNELDIR:-/lib/modules/$kver/build}
vmlinuz=${VMLINUZ:-/boot/vmlinuz-$kver}
out=${OUT:-/tmp/repro-uring-cancel-no-space}
attempts=${ATTEMPTS:-40}
timeout_secs=${TIMEOUT:-15}

build_initrd() {
    if [[ ! -d $kerneldir ]]; then
        echo "KERNELDIR does not exist: $kerneldir" >&2
        exit 1
    fi
    if [[ ! -f $vmlinuz ]]; then
        echo "VMLINUZ does not exist: $vmlinuz" >&2
        exit 1
    fi
    if ! command -v busybox >/dev/null 2>&1; then
        echo "busybox not found in PATH" >&2
        exit 1
    fi

    local build_dir="$out/modbuild"
    rm -rf "$build_dir" "$out/root"
    mkdir -p "$build_dir" "$out/root/bin" "$out/root/proc" "$out/root/sys"
    cp "$here/uring_cancel_no_space.c" "$build_dir/uring_cancel_no_space.c"
    cat >"$build_dir/Makefile" <<'EOF'
obj-m += uring_cancel_no_space.o
EOF

    local make_args=(CONFIG_DEBUG_INFO_BTF_MODULES=)
    if grep -q '^CONFIG_CC_IS_CLANG=y$' "$kerneldir/.config" 2>/dev/null; then
        make_args+=(LLVM=1)
    fi

    make -C "$kerneldir" M="$build_dir" "${make_args[@]}" modules
    cp "$build_dir/uring_cancel_no_space.ko" "$out/root/uring_cancel_no_space.ko"
    rm -rf "$build_dir"

    cp "$(command -v busybox)" "$out/root/bin/busybox"
    chmod 755 "$out/root/bin/busybox"

    cat >"$out/root/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys
mount -t proc proc /proc
mount -t sysfs sysfs /sys

attempts=40
for arg in $(cat /proc/cmdline); do
    case "$arg" in
        repro.attempts=*) attempts=${arg#repro.attempts=} ;;
    esac
done

for dev in /sys/bus/pci/devices/*; do
    vendor=$(cat "$dev/vendor" 2>/dev/null || true)
    device=$(cat "$dev/device" 2>/dev/null || true)
    if [ "$vendor" = "0x1af4" ] && { [ "$device" = "0x1042" ] || [ "$device" = "0x1001" ]; }; then
        bdf=$(basename "$dev")
        if [ -e "$dev/driver/unbind" ]; then
            echo "repro: unbinding virtio-pci from $bdf"
            echo "$bdf" > "$dev/driver/unbind"
        fi
    fi
done

echo "repro: insmod uring_cancel_no_space attempts=$attempts"
insmod /uring_cancel_no_space.ko attempts="$attempts" || echo "repro: insmod returned ($?)"
dmesg | grep uring_cancel_no_space || true
echo "repro: triggering guest reboot to exercise on_executor_drop()"
echo 1 >/proc/sys/kernel/sysrq
echo b >/proc/sysrq-trigger
sleep 5
EOF
    chmod 755 "$out/root/init"

    (cd "$out/root" && find . -print0 | cpio --null -o --format=newc >"$out/initrd.cpio")
    echo "built initrd: $out/initrd.cpio"
}

run_vm() {
    local run_attempts=$1
    local label=$2
    local crosvm_bin=${3:-${CROSVM:-crosvm}}

    if [[ ! -f "$out/initrd.cpio" ]]; then
        build_initrd
    fi

    local disk="$out/disk.img"
    local log="$out/$label.log"
    rm -f "$disk"
    truncate -s 16M "$disk"

    set +e
    timeout -k 2 "$timeout_secs" "$crosvm_bin" run \
        --disable-sandbox --cpus 2 --mem 512 \
        --block "$disk,async-executor=uring" \
        --initrd "$out/initrd.cpio" \
        -p "console=ttyS0,115200 rdinit=/init repro.attempts=$run_attempts" \
        "$vmlinuz" </dev/null >"$log" 2>&1
    local rc=$?
    set -e

    local nop_warns
    nop_warns=$(grep -c 'Failed to add NOP' "$log" || true)
    if [[ $rc -eq 0 ]]; then
        echo "$label: EXITED CLEANLY (exit=0, wake_nop_warns=$nop_warns, log=$log)"
    elif [[ $rc -eq 124 ]]; then
        if grep -q 'vcpu requested reset' "$log"; then
            echo "$label: HUNG IN SHUTDOWN (exit=124 after ${timeout_secs}s, wake_nop_warns=$nop_warns, log=$log)"
        else
            echo "$label: TIMED OUT BEFORE SHUTDOWN (exit=124 after ${timeout_secs}s, wake_nop_warns=$nop_warns, log=$log)"
        fi
    else
        echo "$label: FAILED (exit=$rc, wake_nop_warns=$nop_warns, log=$log)"
    fi
    return "$rc"
}

case "${1:-}" in
    build)
        build_initrd
        ;;
    run)
        run_vm "$attempts" "run" "${2:-}"
        ;;
    baseline)
        run_vm 0 "baseline" "${2:-}"
        ;;
    *)
        echo "Usage: $0 build | run [crosvm_bin] | baseline [crosvm_bin]" >&2
        exit 2
        ;;
esac
