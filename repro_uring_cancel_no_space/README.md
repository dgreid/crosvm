# Reproducer: `UringReactor` loses `ASYNC_CANCEL` on `NoSpace` and hangs on drop

Guest-side reproducer for the crosvm shutdown hang fixed by
`cros_async: retry uring cancellations on drop`.

## How It Works

When crosvm runs `virtio-blk` with `async-executor=uring`:
1. The guest activates 16 virtqueues (creating 16 pending `kick_evt` eventfd
   reads in `UringReactor`).
2. It submits 4 staggered batches of 80 `VIRTIO_BLK_T_FLUSH` requests on
   Q0..Q3 (`320 flushes + 16 kick_evts = 336 PendingOperations` in
   `queue_handlers`). Because each batch is ~81 SQEs, the 256-entry SQ ring
   never fills during submission and `UringReactor::wake()` does not hit
   `NoSpace`.
3. The guest writes `0` to `virtio_pci_common_cfg.device_status`
   (`BlockAsync::reset()` -> `WorkerCmd::AbortQueues`), calling
   `queue_handlers.clear()`.
4. Dropping all 336 `PendingOperation`s synchronously calls `cancel_operation()`
   336 times without calling `ctx.submit()`. After 256 `ASYNC_CANCEL` SQEs fill
   the SQ ring, remaining cancellations (including idle Q4..Q15 `kick_evt`
   reads) fail with `NoSpace` while still setting `data.canceled = true`.
5. The guest triggers reboot (`sysrq-b`); before the fix, `on_executor_drop()`
   skips every entry already marked `canceled == true` and hangs forever
   waiting for the uncancelled idle `kick_evt` reads. After the fix, crosvm
   cancels all remaining pending ops in batches and exits cleanly (`exit=0`).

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
