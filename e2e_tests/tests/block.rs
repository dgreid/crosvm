// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Testing virtio-block.

#![cfg(any(target_os = "android", target_os = "linux"))]

#[cfg(target_arch = "x86_64")]
use std::env;
#[cfg(target_arch = "x86_64")]
use std::fs;
#[cfg(target_arch = "x86_64")]
use std::fs::File;
#[cfg(target_arch = "x86_64")]
use std::io::ErrorKind;
#[cfg(target_arch = "x86_64")]
use std::io::Read;
#[cfg(target_arch = "x86_64")]
use std::io::Write;
#[cfg(target_arch = "x86_64")]
use std::os::unix::net::UnixStream;
#[cfg(target_arch = "x86_64")]
use std::path::Path;
#[cfg(target_arch = "x86_64")]
use std::path::PathBuf;
#[cfg(target_arch = "x86_64")]
use std::process::Child;
#[cfg(target_arch = "x86_64")]
use std::process::Command;
#[cfg(target_arch = "x86_64")]
use std::process::Stdio;
#[cfg(target_arch = "x86_64")]
use std::thread;
use std::time;
#[cfg(target_arch = "x86_64")]
use std::time::Duration;
#[cfg(target_arch = "x86_64")]
use std::time::Instant;

#[cfg(target_arch = "x86_64")]
use anyhow::bail;
#[cfg(target_arch = "x86_64")]
use anyhow::Context;
#[cfg(target_arch = "x86_64")]
use anyhow::Result;
use fixture::utils::create_vu_block_config;
#[cfg(target_arch = "x86_64")]
use fixture::utils::find_crosvm_binary;
use fixture::utils::prepare_disk_img;
use fixture::utils::DEFAULT_BLOCK_SIZE;
use fixture::vhost_user::CmdType;
#[cfg(target_arch = "x86_64")]
use fixture::vhost_user::Config as VuConfig;
use fixture::vhost_user::VhostUserBackend;
use fixture::vm::Config as VmConfig;
use fixture::vm::TestVm;
#[cfg(target_arch = "x86_64")]
use prebuilts::download_file;
use tempfile::NamedTempFile;
#[cfg(target_arch = "x86_64")]
use tempfile::TempDir;

#[cfg(target_arch = "x86_64")]
const CLOUD_HYPERVISOR_BINARY_ENV: &str = "CROSVM_CARGO_TEST_CLOUD_HYPERVISOR_BINARY";
#[cfg(target_arch = "x86_64")]
const PREBUILT_URL: &str = "https://storage.googleapis.com/crosvm/integration_tests";
#[cfg(target_arch = "x86_64")]
const ROOT_DISK_SIZE: u64 = 512 * 1024 * 1024;

/// Tests virtio-blk device is mountable.
// TODO(b/243127498): Add tests for write and sync operations.
#[test]
fn test_mount_block() {
    let config = VmConfig::new();
    mount_block(config);
}

#[test]
fn test_mount_block_disable_sandbox() {
    let config = VmConfig::new().disable_sandbox();
    mount_block(config);
}

fn mount_block(config: VmConfig) {
    let disk = prepare_disk_img();
    let disk_path = disk.path().to_str().unwrap();
    println!("disk={disk_path}");

    let config = config.extra_args(vec!["--block".to_string(), format!("{},ro", disk_path)]);
    let mut vm = TestVm::new(config).unwrap();
    assert_eq!(
        vm.exec_in_guest("mount -t ext4 /dev/vdb /mnt && echo 42")
            .unwrap()
            .stdout
            .trim(),
        "42"
    );
}

/// Tests `crosvm disk resize` works.
#[test]
fn test_resize() {
    let config = VmConfig::new();
    resize(config);
}

#[test]
fn test_resize_disable_sandbox() {
    let config = VmConfig::new().disable_sandbox();
    resize(config);
}

fn resize(config: VmConfig) {
    let disk = prepare_disk_img();
    let disk_path = disk.path().to_str().unwrap().to_string();
    println!("disk={disk_path}");

    let config = config.extra_args(vec!["--block".to_string(), disk_path]);
    let mut vm = TestVm::new(config).unwrap();

    // Check the initial block device size.
    assert_eq!(
        vm.exec_in_guest("blockdev --getsize64 /dev/vdb")
            .unwrap()
            .stdout
            .trim()
            .parse::<u64>()
            .unwrap(),
        DEFAULT_BLOCK_SIZE
    );

    let new_size = DEFAULT_BLOCK_SIZE * 2;

    // The index of the disk to resize.
    let disk_index = 1;

    vm.disk(vec![
        "resize".to_string(),
        disk_index.to_string(),
        new_size.to_string(),
    ])
    .expect("Disk resizing command failed");

    // Allow block device size to be updated within 500ms
    let now = time::Instant::now();

    while now.elapsed() <= time::Duration::from_millis(500) {
        if vm
            .exec_in_guest("blockdev --getsize64 /dev/vdb")
            .unwrap()
            .stdout
            .trim()
            .parse::<u64>()
            .unwrap()
            == new_size
        {
            return;
        }
    }
    // Check the new block device size.
    assert_eq!(
        vm.exec_in_guest("blockdev --getsize64 /dev/vdb")
            .unwrap()
            .stdout
            .trim()
            .parse::<u64>()
            .unwrap(),
        new_size
    );
}

fn run_vhost_user_test(cmd_type: CmdType, config: VmConfig) {
    let socket = NamedTempFile::new().unwrap();
    let disk = prepare_disk_img();

    let vu_config = create_vu_block_config(cmd_type, socket.path(), disk.path());
    let _vu_device = VhostUserBackend::new(vu_config).unwrap();

    let config = config.with_vhost_user("block", socket.path());
    let mut vm = TestVm::new(config).unwrap();
    assert_eq!(
        vm.exec_in_guest("mount -t ext4 /dev/vdb /mnt && echo 42")
            .unwrap()
            .stdout
            .trim(),
        "42"
    );
}

/// Tests vhost-user block device with `crosvm device`.
#[test]
fn vhost_user_mount() {
    let config = VmConfig::new();
    run_vhost_user_test(CmdType::Device, config);
}

/// Tests vhost-user block device with `crosvm devices` (not `device`).
#[test]
fn vhost_user_mount_with_devices() {
    let config = VmConfig::new();
    run_vhost_user_test(CmdType::Devices, config);
}

/// Tests vhost-user block device with `crosvm device`.
#[test]
fn vhost_user_mount_disable_sandbox() {
    let config = VmConfig::new().disable_sandbox();
    run_vhost_user_test(CmdType::Device, config);
}

/// Tests vhost-user block device with `crosvm devices` (not `device`).
#[test]
fn vhost_user_mount_with_devices_disable_sandbox() {
    let config = VmConfig::new().disable_sandbox();
    run_vhost_user_test(CmdType::Devices, config);
}

#[cfg(target_arch = "x86_64")]
fn cloud_hypervisor_binary() -> Result<PathBuf> {
    let path = match env::var_os(CLOUD_HYPERVISOR_BINARY_ENV) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME").context("HOME is not set")?)
            .join("src/cloud-hypervisor/target/release/cloud-hypervisor"),
    };

    if !path.is_file() {
        bail!(
            "Cloud Hypervisor binary not found at {}. Build ~/src/cloud-hypervisor in release \
             mode or set {CLOUD_HYPERVISOR_BINARY_ENV}",
            path.display()
        );
    }
    Ok(path)
}

#[cfg(target_arch = "x86_64")]
fn prebuilt_path(env_name: &str, artifact_name: &str) -> Result<PathBuf> {
    if let Some(path) = env::var_os(env_name) {
        return Ok(PathBuf::from(path));
    }

    let version = include_str!("../guest_under_test/PREBUILT_VERSION").trim();
    let file_name = format!("{artifact_name}-x86_64-{version}");
    let path = env::current_exe()
        .context("failed to resolve current test executable")?
        .parent()
        .context("test executable has no parent directory")?
        .join(&file_name);
    if !path.exists() {
        download_file(&format!("{PREBUILT_URL}/{file_name}"), &path)
            .with_context(|| format!("failed to download {file_name}"))?;
    }
    Ok(path)
}

#[cfg(target_arch = "x86_64")]
fn prepare_writable_root_disk(rootfs: &Path, test_dir: &Path) -> Result<PathBuf> {
    let root_dir = test_dir.join("root");
    let output = Command::new("unsquashfs")
        .args(["-no-progress", "-no-xattrs", "-d"])
        .arg(&root_dir)
        .arg(rootfs)
        .output()
        .context("failed to run unsquashfs")?;
    if !output.status.success() {
        bail!(
            "unsquashfs failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let disk_path = test_dir.join("rootfs.ext4");
    File::create(&disk_path)
        .context("failed to create root disk")?
        .set_len(ROOT_DISK_SIZE)
        .context("failed to size root disk")?;

    let output = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-d"])
        .arg(&root_dir)
        .arg(&disk_path)
        .output()
        .context("failed to run mkfs.ext4")?;
    if !output.status.success() {
        bail!(
            "mkfs.ext4 failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(disk_path)
}

#[cfg(target_arch = "x86_64")]
fn create_vu_block_devices_unlocked_config(disks: &[(&Path, &Path)]) -> VuConfig {
    let mut args = Vec::with_capacity(disks.len() * 2);
    for (socket, disk) in disks {
        args.push("--block".to_string());
        args.push(format!(
            "vhost={},path={},lock=false",
            socket.display(),
            disk.display()
        ));
    }
    VuConfig::new(CmdType::Devices, "block").extra_args(args)
}

#[cfg(target_arch = "x86_64")]
fn create_qcow2_disk(test_dir: &Path, size_bytes: u64) -> Result<PathBuf> {
    let qcow2_path = test_dir.join("data.qcow2");
    let output = Command::new(find_crosvm_binary())
        .arg("create_qcow2")
        .arg(&qcow2_path)
        .arg(size_bytes.to_string())
        .output()
        .context("failed to run `crosvm create_qcow2`")?;
    if !output.status.success() {
        bail!(
            "`crosvm create_qcow2` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(qcow2_path)
}

#[cfg(target_arch = "x86_64")]
fn wait_for_path(path: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            bail!("timed out waiting for {} to appear", path.display());
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn cloud_hypervisor_api_put(
    api_socket: &Path,
    endpoint: &str,
    body: Option<&serde_json::Value>,
    timeout: Duration,
) -> Result<()> {
    let connect_deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match UnixStream::connect(api_socket) {
            Ok(stream) => break stream,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                if Instant::now() >= connect_deadline {
                    bail!(
                        "timed out connecting to Cloud Hypervisor API socket {}: {error}",
                        api_socket.display()
                    );
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to connect to Cloud Hypervisor API socket {}",
                        api_socket.display()
                    )
                });
            }
        }
    };

    stream
        .set_read_timeout(Some(timeout))
        .context("failed to set API read timeout")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .context("failed to set API write timeout")?;

    let request = match body {
        Some(json) => {
            let payload = json.to_string();
            format!(
                "PUT /api/v1/{endpoint} HTTP/1.1\r\nHost: localhost\r\nContent-Type: \
                 application/json\r\nContent-Length: {}\r\n\r\n{}",
                payload.len(),
                payload
            )
        }
        None => format!(
            "PUT /api/v1/{endpoint} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
        ),
    };
    stream
        .write_all(request.as_bytes())
        .with_context(|| format!("failed sending PUT /api/v1/{endpoint}"))?;

    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream
            .read(&mut buf)
            .with_context(|| format!("failed reading response for PUT /api/v1/{endpoint}"))?;
        if n == 0 {
            bail!(
                "Cloud Hypervisor API closed before completing headers for {endpoint}: {}",
                String::from_utf8_lossy(&response)
            );
        }
        response.extend_from_slice(&buf[..n]);
        if let Some(pos) = response.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let headers_str = String::from_utf8_lossy(&response[..header_end]).into_owned();
    let status_line = headers_str.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .with_context(|| format!("malformed HTTP status line for {endpoint}: {status_line:?}"))?;
    if (200..300).contains(&status_code) {
        return Ok(());
    }

    let content_length = headers_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while response.len() < header_end + content_length {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    let error_body = String::from_utf8_lossy(&response[header_end..]);
    bail!("Cloud Hypervisor PUT /api/v1/{endpoint} failed ({status_line}): {error_body}");
}

#[cfg(target_arch = "x86_64")]
struct CloudHypervisorVm {
    name: &'static str,
    process: Option<Child>,
}

#[cfg(target_arch = "x86_64")]
impl CloudHypervisorVm {
    fn spawn_boot(
        name: &'static str,
        binary: &Path,
        kernel: &Path,
        vhost_user_sockets: &[&Path],
        serial_socket: &Path,
        api_socket: &Path,
    ) -> Result<Self> {
        let disks: Vec<String> = vhost_user_sockets
            .iter()
            .map(|socket| {
                format!(
                    "vhost_user=on,socket={},num_queues=1,queue_size=256",
                    socket.display()
                )
            })
            .collect();
        let serial = format!("socket={}", serial_socket.display());
        let mut command = Command::new(binary);
        command
            .arg("--api-socket")
            .arg(api_socket)
            .args(["--cpus", "boot=2"])
            .args(["--memory", "size=512M,shared=on"])
            .arg("--kernel")
            .arg(kernel)
            .args([
                "--cmdline",
                "console=ttyS0 root=/dev/vda rw rootfstype=ext4 init=/bin/sh panic=-1",
            ])
            .arg("--disk")
            .args(&disks)
            .args(["--serial", &serial])
            .args(["--console", "off"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        println!("$ {command:?}");

        Ok(Self {
            name,
            process: Some(
                command
                    .spawn()
                    .context("failed to start Cloud Hypervisor")?,
            ),
        })
    }

    fn spawn_restore(
        name: &'static str,
        binary: &Path,
        snapshot_dir: &Path,
        api_socket: &Path,
    ) -> Result<Self> {
        let restore_arg = format!("source_url=file://{}", snapshot_dir.display());
        let mut command = Command::new(binary);
        command
            .arg("--api-socket")
            .arg(api_socket)
            .args(["--restore", &restore_arg])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        println!("$ {command:?}");

        Ok(Self {
            name,
            process: Some(
                command
                    .spawn()
                    .context("failed to start restored Cloud Hypervisor")?,
            ),
        })
    }

    fn spawn_empty(name: &'static str, binary: &Path, api_socket: &Path) -> Result<Self> {
        let mut command = Command::new(binary);
        command
            .arg("--api-socket")
            .arg(api_socket)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        println!("$ {command:?}");

        Ok(Self {
            name,
            process: Some(
                command
                    .spawn()
                    .context("failed to start destination Cloud Hypervisor")?,
            ),
        })
    }

    fn check_running(&mut self) -> Result<()> {
        if let Some(status) = self
            .process
            .as_mut()
            .expect("Cloud Hypervisor process is missing")
            .try_wait()
            .context("failed to query Cloud Hypervisor")?
        {
            bail!(
                "Cloud Hypervisor ({}) exited unexpectedly: {status}",
                self.name
            );
        }
        Ok(())
    }

    fn wait_exit(mut self, timeout: Duration) -> Result<()> {
        let mut process = self
            .process
            .take()
            .expect("Cloud Hypervisor process is missing");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = process
                .try_wait()
                .context("failed waiting for Cloud Hypervisor exit")?
            {
                let output = process.wait_with_output()?;
                println!(
                    "Cloud Hypervisor ({}) stdout:\n{}",
                    self.name,
                    String::from_utf8_lossy(&output.stdout)
                );
                println!(
                    "Cloud Hypervisor ({}) stderr:\n{}",
                    self.name,
                    String::from_utf8_lossy(&output.stderr)
                );
                if !status.success() {
                    bail!(
                        "Cloud Hypervisor ({}) exited with failure: {status}",
                        self.name
                    );
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                let _ = process.kill();
                let _ = process.wait();
                bail!(
                    "timed out waiting for Cloud Hypervisor ({}) to exit",
                    self.name
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn connect_serial(&mut self, socket: &Path, timeout: Duration) -> Result<UnixStream> {
        let deadline = Instant::now() + timeout;
        loop {
            match UnixStream::connect(socket) {
                Ok(stream) => return Ok(stream),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) =>
                {
                    self.check_running()?;
                    if Instant::now() >= deadline {
                        bail!("timed out connecting to Cloud Hypervisor serial socket: {error}");
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(error).context("failed to connect to serial socket"),
            }
        }
    }

    fn read_until(
        &mut self,
        stream: &mut UnixStream,
        marker: &str,
        timeout: Duration,
    ) -> Result<String> {
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .context("failed to set serial timeout")?;
        let deadline = Instant::now() + timeout;
        let mut output = Vec::new();
        let mut buffer = [0u8; 4096];

        loop {
            match stream.read(&mut buffer) {
                Ok(0) => bail!(
                    "Cloud Hypervisor ({}) serial socket closed before {marker:?}; output:\n{}",
                    self.name,
                    String::from_utf8_lossy(&output)
                ),
                Ok(count) => {
                    output.extend_from_slice(&buffer[..count]);
                    if String::from_utf8_lossy(&output).contains(marker) {
                        return Ok(String::from_utf8_lossy(&output).into_owned());
                    }
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    self.check_running()?;
                    if Instant::now() >= deadline {
                        bail!(
                            "timed out waiting for {marker:?} on Cloud Hypervisor ({}) serial \
                             console; output:\n{}",
                            self.name,
                            String::from_utf8_lossy(&output)
                        );
                    }
                }
                Err(error) => return Err(error).context("failed reading serial console"),
            }
        }
    }

    fn write_serial(stream: &mut UnixStream, command: &str) -> Result<()> {
        // The emulated UART has a small receive FIFO. Pace long commands below the configured
        // serial line rate so Cloud Hypervisor does not inject bytes faster than the guest can
        // consume them.
        for chunk in command.as_bytes().chunks(16) {
            stream
                .write_all(chunk)
                .context("failed writing to serial console")?;
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
}

#[cfg(target_arch = "x86_64")]
impl Drop for CloudHypervisorVm {
    fn drop(&mut self) {
        let Some(mut process) = self.process.take() else {
            return;
        };
        if process.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = process.kill();
        }
        match process.wait_with_output() {
            Ok(output) => {
                println!(
                    "Cloud Hypervisor ({}) stdout:\n{}",
                    self.name,
                    String::from_utf8_lossy(&output.stdout)
                );
                println!(
                    "Cloud Hypervisor ({}) stderr:\n{}",
                    self.name,
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Err(error) => println!(
                "failed to collect Cloud Hypervisor ({}) output: {error}",
                self.name
            ),
        }
    }
}

/// Boots Cloud Hypervisor against `crosvm devices --block` with both a raw ext4 root disk and a
/// QCOW2 data disk, snapshots the paused VM via `VHOST_USER_PROTOCOL_F_DEVICE_STATE`, and
/// restores onto a fresh `crosvm devices` backend while verifying SHA-256 checksums across both
/// disks.
#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires a Cloud Hypervisor checkout and local KVM access"]
fn cloud_hypervisor_vhost_user_blk_snapshot_restore() -> Result<()> {
    let cloud_hypervisor = cloud_hypervisor_binary()?;
    let kernel = prebuilt_path("CROSVM_CARGO_TEST_KERNEL_IMAGE", "guest-bzimage")?;
    let rootfs = prebuilt_path("CROSVM_CARGO_TEST_ROOTFS_IMAGE", "guest-rootfs")?;
    let test_dir = TempDir::new().context("failed to create test directory")?;
    let root_disk = prepare_writable_root_disk(&rootfs, test_dir.path())?;
    let qcow2_disk = create_qcow2_disk(test_dir.path(), 64 * 1024 * 1024)?;

    let root_vu_socket = test_dir.path().join("vhost-user-root.sock");
    let qcow2_vu_socket = test_dir.path().join("vhost-user-qcow2.sock");
    let api_socket = test_dir.path().join("api.sock");
    let serial_socket = test_dir.path().join("serial.sock");
    let snapshot_dir = test_dir.path().join("snapshot");
    fs::create_dir(&snapshot_dir).context("failed to create snapshot directory")?;

    let backend = VhostUserBackend::new(create_vu_block_devices_unlocked_config(&[
        (&root_vu_socket, &root_disk),
        (&qcow2_vu_socket, &qcow2_disk),
    ]))?;
    wait_for_path(&root_vu_socket, Duration::from_secs(5))?;
    wait_for_path(&qcow2_vu_socket, Duration::from_secs(5))?;

    let mut vm = CloudHypervisorVm::spawn_boot(
        "source",
        &cloud_hypervisor,
        &kernel,
        &[&root_vu_socket, &qcow2_vu_socket],
        &serial_socket,
        &api_socket,
    )?;
    let mut serial = vm.connect_serial(&serial_socket, Duration::from_secs(10))?;

    vm.read_until(&mut serial, "# ", Duration::from_secs(60))
        .context("guest did not boot to a shell prompt")?;
    CloudHypervisorVm::write_serial(&mut serial, "stty -echo\n")?;
    vm.read_until(&mut serial, "# ", Duration::from_secs(5))?;

    CloudHypervisorVm::write_serial(
        &mut serial,
        "set -e; \
         mount -t devtmpfs dev /dev 2>/dev/null || true; \
         dd if=/dev/urandom of=/snap-raw.bin bs=4K count=512 oflag=direct status=none; \
         sha256sum /snap-raw.bin > /snap-raw.sha256; \
         dd if=/snap-raw.bin of=/dev/vdb bs=4K count=512 oflag=direct status=none; \
         sync; \
         echo CROSVM_SNAP_READY\n",
    )?;
    vm.read_until(&mut serial, "CROSVM_SNAP_READY", Duration::from_secs(30))
        .context("guest failed to prepare raw and QCOW2 snapshot payloads")?;

    cloud_hypervisor_api_put(&api_socket, "vm.pause", None, Duration::from_secs(30))
        .context("failed to pause VM before snapshot")?;
    cloud_hypervisor_api_put(
        &api_socket,
        "vm.snapshot",
        Some(&serde_json::json!({
            "destination_url": format!("file://{}", snapshot_dir.display()),
        })),
        Duration::from_secs(60),
    )
    .context("failed to snapshot VM")?;

    drop(serial);
    drop(vm);
    backend.wait_with_output()?;

    let _ = fs::remove_file(&root_vu_socket);
    let _ = fs::remove_file(&qcow2_vu_socket);
    let _ = fs::remove_file(&serial_socket);
    let restored_backend = VhostUserBackend::new(create_vu_block_devices_unlocked_config(&[
        (&root_vu_socket, &root_disk),
        (&qcow2_vu_socket, &qcow2_disk),
    ]))?;
    wait_for_path(&root_vu_socket, Duration::from_secs(5))?;
    wait_for_path(&qcow2_vu_socket, Duration::from_secs(5))?;

    let restored_api_socket = test_dir.path().join("restored-api.sock");
    let mut restored_vm = CloudHypervisorVm::spawn_restore(
        "restored",
        &cloud_hypervisor,
        &snapshot_dir,
        &restored_api_socket,
    )?;
    let mut restored_serial =
        restored_vm.connect_serial(&serial_socket, Duration::from_secs(10))?;

    cloud_hypervisor_api_put(
        &restored_api_socket,
        "vm.resume",
        None,
        Duration::from_secs(30),
    )
    .context("failed to resume restored VM")?;

    CloudHypervisorVm::write_serial(&mut restored_serial, "\n")?;
    restored_vm
        .read_until(&mut restored_serial, "# ", Duration::from_secs(15))
        .context("restored guest did not respond on serial console")?;
    CloudHypervisorVm::write_serial(
        &mut restored_serial,
        "sha256sum -c /snap-raw.sha256 && \
         dd if=/dev/vdb of=/qcow2-readback.bin bs=4K count=512 iflag=direct status=none && \
         cmp -s /snap-raw.bin /qcow2-readback.bin && \
         echo CROSVM_RESTORE_PASS\n",
    )?;
    restored_vm
        .read_until(
            &mut restored_serial,
            "CROSVM_RESTORE_PASS",
            Duration::from_secs(30),
        )
        .context("restored guest failed raw or QCOW2 SHA-256 verification")?;

    drop(restored_serial);
    drop(restored_vm);
    restored_backend.wait_with_output()?;
    Ok(())
}

/// Boots Cloud Hypervisor against `crosvm devices --block vhost=<sock>,path=<raw>,lock=false`,
/// runs precopy live migration (`vm.receive-migration` + `vm.send-migration`) under continuous
/// guest direct I/O (`VHOST_F_LOG_ALL` + `LOG_SHMFD`), and then snapshots and restores the
/// migrated VM while verifying SHA-256 checksums across each transition.
#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires a Cloud Hypervisor checkout and local KVM access"]
fn cloud_hypervisor_vhost_user_blk_live_migration() -> Result<()> {
    let cloud_hypervisor = cloud_hypervisor_binary()?;
    let kernel = prebuilt_path("CROSVM_CARGO_TEST_KERNEL_IMAGE", "guest-bzimage")?;
    let rootfs = prebuilt_path("CROSVM_CARGO_TEST_ROOTFS_IMAGE", "guest-rootfs")?;
    let test_dir = TempDir::new().context("failed to create test directory")?;
    let root_disk = prepare_writable_root_disk(&rootfs, test_dir.path())?;
    let vhost_user_socket = test_dir.path().join("vhost-user.sock");

    let src_api_socket = test_dir.path().join("src-api.sock");
    let serial_socket = test_dir.path().join("serial.sock");
    let snapshot_dir = test_dir.path().join("snapshot");
    fs::create_dir(&snapshot_dir).context("failed to create snapshot directory")?;

    let mut src_backend = VhostUserBackend::new(create_vu_block_devices_unlocked_config(&[(
        &vhost_user_socket,
        &root_disk,
    )]))?;
    wait_for_path(&vhost_user_socket, Duration::from_secs(5))?;

    let mut src_vm = CloudHypervisorVm::spawn_boot(
        "source",
        &cloud_hypervisor,
        &kernel,
        &[&vhost_user_socket],
        &serial_socket,
        &src_api_socket,
    )?;
    let mut src_serial = src_vm.connect_serial(&serial_socket, Duration::from_secs(10))?;

    src_vm
        .read_until(&mut src_serial, "# ", Duration::from_secs(60))
        .context("source guest did not boot to a shell prompt")?;
    CloudHypervisorVm::write_serial(&mut src_serial, "stty -echo\n")?;
    src_vm.read_until(&mut src_serial, "# ", Duration::from_secs(5))?;

    CloudHypervisorVm::write_serial(
        &mut src_serial,
        "rm -f /mig-io.stop /mig-io.done /mig-io.fail /mig-io.iters; \
         dd if=/dev/urandom of=/mig-seed.bin bs=4K count=512 oflag=direct status=none && \
         set -- $(sha256sum /mig-seed.bin) && echo \"$1\" > /mig-seed.sha256 && \
         ( \
           i=0; \
           while [ ! -f /mig-io.stop ]; do \
             dd if=/mig-seed.bin of=/mig-work.bin bs=4K count=512 oflag=direct status=none || { touch /mig-io.fail; break; }; \
             dd if=/mig-work.bin of=/dev/null bs=4K count=512 iflag=direct status=none || { touch /mig-io.fail; break; }; \
             i=$((i + 1)); \
             echo \"$i\" > /mig-io.iters; \
           done; \
           set -- $(sha256sum /mig-work.bin); echo \"$1\" > /mig-work.sha256; \
           sync; \
           touch /mig-io.done; \
         ) & \
         while [ ! -s /mig-io.iters ]; do sleep 1; done; \
         echo CROSVM_MIG_IO_ACTIVE\n",
    )?;
    src_vm
        .read_until(
            &mut src_serial,
            "CROSVM_MIG_IO_ACTIVE",
            Duration::from_secs(30),
        )
        .context("guest direct-I/O workload did not start before live migration")?;

    let dest_api_socket = test_dir.path().join("dest-api.sock");
    let dest_serial_socket = test_dir.path().join("dest-serial.sock");
    let mig_socket = test_dir.path().join("migration.sock");
    let _ = fs::remove_file(&serial_socket);

    let mut dest_vm = CloudHypervisorVm::spawn_empty("dest", &cloud_hypervisor, &dest_api_socket)?;
    wait_for_path(&dest_api_socket, Duration::from_secs(10))?;

    let receive_api_socket = dest_api_socket.clone();
    let receive_mig_socket = mig_socket.clone();
    let receive_serial_socket = dest_serial_socket.clone();
    let receive_handle = thread::spawn(move || {
        cloud_hypervisor_api_put(
            &receive_api_socket,
            "vm.receive-migration",
            Some(&serde_json::json!({
                "receiver_url": format!("unix:{}", receive_mig_socket.display()),
                "serial": {
                    "mode": "Socket",
                    "socket": receive_serial_socket.display().to_string(),
                },
            })),
            Duration::from_secs(120),
        )
    });
    wait_for_path(&mig_socket, Duration::from_secs(10))?;

    let primary_serial_path = dest_serial_socket.clone();
    let fallback_serial_path = serial_socket.clone();
    let dest_serial_handle = thread::spawn(move || -> Result<(UnixStream, PathBuf)> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            for candidate in [&primary_serial_path, &fallback_serial_path] {
                if candidate.exists() {
                    if let Ok(stream) = UnixStream::connect(candidate) {
                        return Ok((stream, candidate.clone()));
                    }
                }
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for destination serial socket");
            }
            thread::sleep(Duration::from_millis(25));
        }
    });

    let handoff_socket = vhost_user_socket.clone();
    let handoff_disk = root_disk.clone();
    let handoff_handle = thread::spawn(move || -> Result<VhostUserBackend> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if src_backend.try_wait()?.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for source vhost-user-blk backend to exit during migration"
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
        src_backend.wait_with_output()?;
        let _ = fs::remove_file(&handoff_socket);
        let dest_backend = VhostUserBackend::new(create_vu_block_devices_unlocked_config(&[(
            &handoff_socket,
            &handoff_disk,
        )]))?;
        wait_for_path(&handoff_socket, Duration::from_secs(5))?;
        Ok(dest_backend)
    });

    cloud_hypervisor_api_put(
        &src_api_socket,
        "vm.send-migration",
        Some(&serde_json::json!({
            "destination_url": format!("unix:{}", mig_socket.display()),
        })),
        Duration::from_secs(120),
    )
    .context("failed to initiate precopy live migration")?;

    receive_handle
        .join()
        .map_err(|_| anyhow::anyhow!("receive-migration thread panicked"))?
        .context("destination vm.receive-migration failed")?;
    let dest_backend = handoff_handle
        .join()
        .map_err(|_| anyhow::anyhow!("vhost-user backend handoff thread panicked"))?
        .context("failed to hand off vhost-user-blk backend during migration")?;

    drop(src_serial);
    src_vm
        .wait_exit(Duration::from_secs(30))
        .context("source VM did not exit cleanly after live migration")?;

    let (mut dest_serial, active_serial_socket) = dest_serial_handle
        .join()
        .map_err(|_| anyhow::anyhow!("destination serial connect thread panicked"))?
        .context("failed to connect to migrated VM serial console")?;
    CloudHypervisorVm::write_serial(&mut dest_serial, "\n")?;
    dest_vm
        .read_until(&mut dest_serial, "# ", Duration::from_secs(15))
        .context("migrated guest did not respond on destination serial console")?;
    CloudHypervisorVm::write_serial(
        &mut dest_serial,
        "touch /mig-io.stop; \
         while [ ! -f /mig-io.done ]; do sleep 1; done; \
         if [ -e /mig-io.fail ]; then echo CROSVM_MIGRATION_FAIL; \
         elif cmp -s /mig-seed.sha256 /mig-work.sha256 && \
              dd if=/mig-work.bin of=/post-mig.bin bs=4K count=512 iflag=direct oflag=direct status=none && \
              set -- $(sha256sum /post-mig.bin) && [ \"$1\" = \"$(cat /mig-seed.sha256)\" ]; then \
           echo CROSVM_MIGRATION_PASS; \
         else \
           echo CROSVM_MIGRATION_FAIL; \
         fi; \
         echo CROSVM_MIGRATION_DONE\n",
    )?;
    let mig_output = dest_vm
        .read_until(
            &mut dest_serial,
            "CROSVM_MIGRATION_DONE",
            Duration::from_secs(60),
        )
        .context("migrated guest did not complete post-migration verification")?;
    if !mig_output.contains("CROSVM_MIGRATION_PASS") {
        bail!("post-migration SHA-256 / direct-I/O verification failed:\n{mig_output}");
    }

    CloudHypervisorVm::write_serial(
        &mut dest_serial,
        "set -e; \
         dd if=/dev/urandom of=/snap-data.bin bs=4K count=512 oflag=direct status=none; \
         sha256sum /snap-data.bin > /snap-data.sha256; \
         sync; \
         echo CROSVM_SNAP_READY\n",
    )?;
    dest_vm
        .read_until(
            &mut dest_serial,
            "CROSVM_SNAP_READY",
            Duration::from_secs(30),
        )
        .context("migrated guest failed to prepare snapshot payload")?;

    cloud_hypervisor_api_put(&dest_api_socket, "vm.pause", None, Duration::from_secs(30))
        .context("failed to pause migrated VM")?;
    cloud_hypervisor_api_put(
        &dest_api_socket,
        "vm.snapshot",
        Some(&serde_json::json!({
            "destination_url": format!("file://{}", snapshot_dir.display()),
        })),
        Duration::from_secs(60),
    )
    .context("failed to snapshot migrated VM")?;

    drop(dest_serial);
    drop(dest_vm);
    dest_backend.wait_with_output()?;

    let _ = fs::remove_file(&vhost_user_socket);
    let _ = fs::remove_file(&active_serial_socket);
    let restored_backend = VhostUserBackend::new(create_vu_block_devices_unlocked_config(&[(
        &vhost_user_socket,
        &root_disk,
    )]))?;
    wait_for_path(&vhost_user_socket, Duration::from_secs(5))?;

    let restored_api_socket = test_dir.path().join("restored-api.sock");
    let mut restored_vm = CloudHypervisorVm::spawn_restore(
        "restored",
        &cloud_hypervisor,
        &snapshot_dir,
        &restored_api_socket,
    )?;
    let mut restored_serial =
        restored_vm.connect_serial(&active_serial_socket, Duration::from_secs(10))?;

    cloud_hypervisor_api_put(
        &restored_api_socket,
        "vm.resume",
        None,
        Duration::from_secs(30),
    )
    .context("failed to resume restored VM")?;

    CloudHypervisorVm::write_serial(&mut restored_serial, "\n")?;
    restored_vm
        .read_until(&mut restored_serial, "# ", Duration::from_secs(15))
        .context("restored guest did not respond on serial console")?;
    CloudHypervisorVm::write_serial(
        &mut restored_serial,
        "sha256sum -c /snap-data.sha256 && \
         cmp -s /mig-seed.sha256 /mig-work.sha256 && \
         dd if=/snap-data.bin of=/dev/null bs=4K iflag=direct status=none && \
         echo CROSVM_RESTORE_PASS\n",
    )?;
    restored_vm
        .read_until(
            &mut restored_serial,
            "CROSVM_RESTORE_PASS",
            Duration::from_secs(30),
        )
        .context("restored guest failed SHA-256 / direct-I/O check")?;

    drop(restored_serial);
    drop(restored_vm);
    restored_backend.wait_with_output()?;
    Ok(())
}
