// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Turns off bhyve dirty page tracking for the instances on a sled.
//!
//! This is a workaround for illumos issue 18903, and it should be deleted
//! when the fix for that issue is in Helios.
//!
//! # The problem
//!
//! propolis creates every instance with dirty page tracking on. With
//! tracking on, bhyve stores to a nested page table entry each time it
//! releases a guest page that was held for writing, even when the entry
//! already has the dirty bit. On a sled that is itself a KVM guest, every
//! one of those stores traps to KVM. An instance on such a sled runs several
//! times slower than it should.
//!
//! # The workaround
//!
//! `voxel launch` stages [`MARKER`] in the cargo-bay of each sled when the
//! rack has instances and the host is Linux, unless the configuration says
//! to leave tracking on. `voxel-init gimlet` then starts [`watch`] as a
//! detached process. [`watch`] polls `/dev/vmm` and turns tracking off for
//! each VM that has it on, with the same `VM_NPT_OPERATION` ioctl that
//! propolis could issue itself.
//!
//! # What it costs
//!
//! An instance without tracking cannot be migrated to another sled. The
//! migration source asks the kernel which pages are dirty, and the kernel
//! answers `EPERM` when tracking is off, so the migration fails with an
//! error. Set `topology.instance_dirty_tracking = true` to test migration.
//!
//! The watcher is not restarted when a sled reboots.

use crate::sys::{note, warn};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The file `voxel launch` stages to ask for this workaround.
const MARKER: &str = "/opt/cargo-bay/no-instance-dirty-tracking";
/// The directory with one device per VM on this sled.
const VMM_DIR: &str = "/dev/vmm";
const LOG: &str = "/tmp/dirty-tracking.log";
const POLL: Duration = Duration::from_secs(2);

// From illumos `sys/vmm_dev.h`.
const VMM_IOC_BASE: i32 = ((b'v' as i32) << 16) | ((b'm' as i32) << 8);
const VM_NPT_OPERATION: i32 = VMM_IOC_BASE | 0x28;
const VNO_OP_GET_TRACK_DIRTY: u32 = 0x20;
const VNO_OP_DIS_TRACK_DIRTY: u32 = 0x22;

/// illumos `struct vm_npt_operation`.
#[repr(C)]
struct VmNptOperation {
    vno_gpa: u64,
    vno_len: u64,
    vno_bitmap: *mut u8,
    vno_operation: u32,
}

/// Issue one of the tracking operations on an open VM device, and return
/// the ioctl's result. For `VNO_OP_GET_TRACK_DIRTY` the result is 1 when
/// tracking is on and 0 when it is off.
fn npt_operation(vm: &fs::File, operation: u32) -> io::Result<i32> {
    let mut vno = VmNptOperation {
        vno_gpa: 0,
        vno_len: 0,
        vno_bitmap: std::ptr::null_mut(),
        vno_operation: operation,
    };
    // SAFETY: `vm` is an open file descriptor for the whole call. `vno` is a
    // valid `vm_npt_operation` that the kernel only reads. The tracking
    // operations use no bitmap, so the kernel does not follow the null
    // `vno_bitmap`.
    let result =
        unsafe { libc::ioctl(vm.as_raw_fd(), VM_NPT_OPERATION as _, &mut vno) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

/// Turn tracking off for the VM at `path` if it is on. Returns whether this
/// call turned it off.
fn disable(path: &str) -> io::Result<bool> {
    let vm = fs::OpenOptions::new().read(true).write(true).open(path)?;
    if npt_operation(&vm, VNO_OP_GET_TRACK_DIRTY)? == 0 {
        return Ok(false);
    }
    npt_operation(&vm, VNO_OP_DIS_TRACK_DIRTY)?;
    Ok(true)
}

/// Whether `e` is what opening the device of a VM under destruction returns.
fn is_vm_going_away(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENXIO)
}

/// Start the watcher if `voxel launch` asked for it. The watcher runs in its
/// own session with its output in [`LOG`], so it outlives the launch command
/// that started `voxel-init`.
pub fn maybe_start() -> Result<()> {
    if fs::metadata(MARKER).is_err() {
        return Ok(());
    }
    let exe = std::env::current_exe().context("current_exe")?;
    let log = fs::File::create(LOG).with_context(|| format!("create {LOG}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("dirty-tracking-off")
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("clone the log handle")?)
        .stderr(log);
    // SAFETY: `setsid` is async-signal-safe, and the closure does nothing
    // else between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn().context("spawn the dirty tracking watcher")?;
    note(format!(
        "instance dirty page tracking will be turned off (pid {}), log {LOG}",
        child.id()
    ));
    Ok(())
}

/// The watcher, run as `voxel-init dirty-tracking-off`. It never returns.
///
/// It keeps no record of the VMs it has handled. An instance that is stopped
/// and started again gets a new VM with the same name and with tracking on,
/// so the watcher asks the kernel for the state of every VM on every pass.
pub fn watch() -> ! {
    note(format!("turning off dirty page tracking for VMs in {VMM_DIR}"));
    // The last error for each VM, so that a persistent failure is logged
    // once and not on every pass.
    let mut errors: BTreeMap<String, String> = BTreeMap::new();
    loop {
        // The directory does not exist until the first VM is created.
        let names: Vec<String> = fs::read_dir(VMM_DIR)
            .map(|dir| {
                dir.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default();
        errors.retain(|name, _| names.contains(name));
        for name in names {
            match disable(&format!("{VMM_DIR}/{name}")) {
                Ok(true) => {
                    note(format!("{name}: dirty page tracking turned off"));
                    errors.remove(&name);
                }
                Ok(false) => {
                    errors.remove(&name);
                }
                // The device of a VM that is being destroyed stays in the
                // directory for a moment and can no longer be opened. The
                // next pass finds it gone.
                Err(e) if is_vm_going_away(&e) => {}
                Err(e) => {
                    let e = e.to_string();
                    if errors.get(&name) != Some(&e) {
                        warn(format!(
                            "{name}: cannot turn off dirty page tracking: {e}"
                        ));
                        errors.insert(name, e);
                    }
                }
            }
        }
        std::thread::sleep(POLL);
    }
}
