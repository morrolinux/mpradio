//! USB stick handling: find it, mount it read-only, notice when it goes away.
//!
//! Read-only means an unplug or a power cut can never corrupt the stick.

use std::ffi::CString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Mounted(PathBuf),
    Removed,
}

#[derive(Debug)]
pub enum Storage {
    /// A directory given on the command line (development on a PC).
    Fixed { dir: PathBuf, announced: bool },
    /// Auto-mounted USB mass storage.
    Usb { mount_point: PathBuf, device: Option<String> },
}

/// Block devices of USB sticks: `sd*` disks, using their partitions when present.
fn candidates() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/block") else { return out };
    let mut disks: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("sd"))
        .collect();
    disks.sort();
    for disk in disks {
        let mut parts: Vec<String> = std::fs::read_dir(format!("/sys/block/{disk}"))
            .map(|it| {
                it.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(&disk) && n.len() > disk.len())
                    .collect()
            })
            .unwrap_or_default();
        parts.sort();
        if parts.is_empty() {
            out.push((disk.clone(), disk));
        } else {
            out.extend(parts.into_iter().map(|p| (disk.clone(), p)));
        }
    }
    out
}

fn mount_ro(dev: &str, target: &Path) -> std::io::Result<&'static str> {
    let src = CString::new(format!("/dev/{dev}")).map_err(std::io::Error::other)?;
    let dst = CString::new(target.as_os_str().as_encoded_bytes()).map_err(std::io::Error::other)?;
    let mut last = std::io::Error::other("no filesystem matched");
    for (fs, opts) in [("vfat", "utf8,shortname=mixed"), ("exfat", "iocharset=utf8"), ("ext4", ""), ("ntfs3", "")] {
        let fs_c = CString::new(fs).unwrap();
        let opts_c = CString::new(opts).unwrap();
        // SAFETY: all pointers are valid NUL-terminated strings for the duration of the call.
        let r = unsafe {
            libc::mount(
                src.as_ptr(),
                dst.as_ptr(),
                fs_c.as_ptr(),
                libc::MS_RDONLY | libc::MS_NOATIME | libc::MS_NODEV | libc::MS_NOSUID | libc::MS_NOEXEC,
                opts_c.as_ptr() as *const libc::c_void,
            )
        };
        if r == 0 {
            return Ok(fs);
        }
        last = std::io::Error::last_os_error();
    }
    Err(last)
}

fn is_mountpoint(p: &Path) -> bool {
    std::fs::read_to_string("/proc/mounts")
        .map(|m| m.lines().any(|l| l.split_whitespace().nth(1) == Some(&*p.to_string_lossy())))
        .unwrap_or(false)
}

impl Storage {
    pub fn fixed(dir: PathBuf) -> Self {
        Storage::Fixed { dir, announced: false }
    }

    pub fn usb(mount_point: PathBuf) -> Self {
        Storage::Usb { mount_point, device: None }
    }

    pub fn root(&self) -> Option<&Path> {
        match self {
            Storage::Fixed { dir, .. } => Some(dir),
            Storage::Usb { mount_point, device: Some(_) } => Some(mount_point),
            Storage::Usb { .. } => None,
        }
    }

    /// Check for insertion/removal. Cheap: a couple of directory reads.
    pub fn poll(&mut self) -> Option<Event> {
        match self {
            Storage::Fixed { dir, announced } => {
                if *announced {
                    return None;
                }
                *announced = true;
                Some(Event::Mounted(dir.clone()))
            }
            Storage::Usb { mount_point, device } => {
                if let Some(dev) = device {
                    let present = if dev == "external" {
                        is_mountpoint(mount_point)
                    } else {
                        Path::new("/sys/class/block").join(&*dev).exists()
                    };
                    if present {
                        return None;
                    }
                    log::warn!("USB storage /dev/{dev} removed");
                    let dst = CString::new(mount_point.as_os_str().as_encoded_bytes()).unwrap();
                    // SAFETY: valid path; lazy detach because files may still be open.
                    unsafe { libc::umount2(dst.as_ptr(), libc::MNT_DETACH) };
                    *device = None;
                    return Some(Event::Removed);
                }
                if is_mountpoint(mount_point) {
                    // Mounted by someone else (e.g. by hand while debugging).
                    *device = Some("external".into());
                    return Some(Event::Mounted(mount_point.clone()));
                }
                let _ = std::fs::create_dir_all(&*mount_point);
                for (_disk, part) in candidates() {
                    match mount_ro(&part, mount_point) {
                        Ok(fs) => {
                            log::info!("mounted /dev/{part} ({fs}) read-only on {}", mount_point.display());
                            *device = Some(part);
                            return Some(Event::Mounted(mount_point.clone()));
                        }
                        Err(e) => log::debug!("mount /dev/{part}: {e}"),
                    }
                }
                None
            }
        }
    }
}
