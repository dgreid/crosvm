# Reproducer: `UringReactor::wake()` leaks `OpStatus::Nop` on `NoSpace`

Guest-side reproducer for the crosvm shutdown hang fixed by
`cros_async: don't leak Nop when wake() fails`.

## How It Works

When crosvm runs `virtio-blk` with `async-executor=uring`:
1. The guest activates 1 virtqueue and kicks 255 `VIRTIO_BLK_T_FLUSH` requests
   chained to shared status descriptor `desc[255]`.
2. In one `PROCESSING` tick, the block worker queues `1 (kick_evt) + 255
   (fsync) = 256` SQEs (filling the 256-entry SQ ring), transitions `state` to
   `WAITING`, and blocks in `io_uring_enter(256, 1, GETEVENTS)` with
   `added == 256`.
3. A second vCPU writes `0` to `virtio_pci_common_cfg.device_status`
   (`BlockAsync::reset()`), waking the executor from outside the worker thread.
4. `UringReactor::wake()` calls `add_nop()` -> `Err(NoSpace)`, logs
   `Failed to add NOP for waking up executor`, and (before the fix) still
   inserts a phantom `OpStatus::Nop` into `ring.ops`.
5. The guest triggers reboot (`sysrq-b`); before the fix, crosvm hangs forever
   in `UringReactor::on_executor_drop()` waiting for the phantom `Nop`. After
   the fix, crosvm exits cleanly (`exit=0`) even when `wake()` hits `NoSpace`.

## Usage

Prerequisites: `/dev/kvm`, `busybox`, and kernel headers (`KERNELDIR`) matching
the guest kernel (`VMLINUZ`). Defaults use the running host kernel.

```bash
chmod +x repro.sh
./repro.sh build

# Run reproducer (exits 124 / HUNG before fix, exits 0 after fix):
./repro.sh run /path/to/crosvm

# Optional baseline (0 trigger iterations; always exits 0):
./repro.sh baseline /path/to/crosvm
```

Optional environment overrides: `KERNELDIR`, `VMLINUZ`, `CROSVM`, `OUT`,
`ATTEMPTS` (default `40`), `TIMEOUT` (default `15`).
