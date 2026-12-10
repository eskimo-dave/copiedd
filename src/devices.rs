//! Drive discovery (via lsblk) and mount/swap inspection.

use crate::util::human_bytes;
use serde_json::Value;
use std::fs;
use std::process::Command;

#[derive(Clone, Debug, PartialEq)]
pub struct Drive {
    pub path: String,
    pub size: u64,
    pub model: String,
    pub transport: String,
    pub removable: bool,
    pub readonly: bool,
    pub is_partition: bool,
    pub label: String,
    pub fstype: String,
    pub mounts: Vec<String>,
    /// Holds the running system (/, /boot, /usr, swap, live medium...).
    pub system: bool,
}

impl Drive {
    pub fn is_external(&self) -> bool {
        self.transport == "usb" || self.removable || self.path.contains("mmcblk")
    }

    pub fn short_name(&self) -> &str {
        self.path.trim_start_matches("/dev/")
    }

    pub fn display(&self) -> String {
        let mut s = if self.is_partition {
            let mut s = format!("    {}  [{}]", self.short_name(), human_bytes(self.size));
            if !self.label.is_empty() {
                s.push_str(&format!("  {}", self.label));
            }
            if !self.fstype.is_empty() {
                s.push_str(&format!("  ({})", self.fstype));
            }
            s
        } else {
            let mut s = format!("{}  [{}]", self.short_name(), human_bytes(self.size));
            if !self.model.is_empty() {
                s.push_str(&format!("  {}", self.model));
            }
            if self.transport == "usb" {
                s.push_str("  USB");
            }
            s
        };
        if self.readonly {
            s.push_str("  (read-only)");
        }
        if self.system {
            s.push_str("  (SYSTEM)");
        }
        s
    }
}

pub fn is_system_mount(m: &str) -> bool {
    matches!(
        m,
        "/" | "/boot" | "/boot/efi" | "/usr" | "/var" | "/home" | "/opt" | "/etc" | "[SWAP]"
    ) || m.starts_with("/boot/")
        || m.starts_with("/run/live")
        || m.starts_with("/lib/live")
        || m == "/cdrom"
}

fn jstr(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn ju64(v: &Value, k: &str) -> u64 {
    match v.get(k) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

// lsblk prints booleans as true/false (new) or "1"/"0" (old).
fn jbool(v: &Value, k: &str) -> bool {
    match v.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "1" || s == "true",
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        _ => false,
    }
}

fn collect_mounts(node: &Value, out: &mut Vec<String>) {
    if let Some(Value::Array(a)) = node.get("mountpoints") {
        out.extend(a.iter().filter_map(|m| m.as_str()).map(String::from));
    } else if let Some(s) = node.get("mountpoint").and_then(Value::as_str) {
        out.push(s.to_string());
    }
    if let Some(Value::Array(children)) = node.get("children") {
        for c in children {
            collect_mounts(c, out);
        }
    }
}

fn lsblk_json() -> Result<Value, String> {
    // MOUNTPOINTS exists on util-linux >= 2.37; older versions only have MOUNTPOINT.
    let mut last_err = String::from("lsblk failed");
    for mount_col in ["MOUNTPOINTS", "MOUNTPOINT"] {
        let cols = format!("NAME,SIZE,MODEL,TRAN,RM,TYPE,RO,FSTYPE,LABEL,{mount_col}");
        match Command::new("lsblk")
            .args(["-J", "-b", "-p", "-o", &cols])
            .output()
        {
            Ok(out) if out.status.success() => {
                return serde_json::from_slice(&out.stdout)
                    .map_err(|e| format!("cannot parse lsblk output: {e}"));
            }
            Ok(out) => last_err = String::from_utf8_lossy(&out.stderr).trim().to_string(),
            Err(e) => return Err(format!("cannot run lsblk (is util-linux installed?): {e}")),
        }
    }
    Err(last_err)
}

fn make_drive(node: &Value, is_partition: bool, parent: Option<&Drive>) -> Drive {
    let mut mounts = Vec::new();
    collect_mounts(node, &mut mounts);
    let system = mounts.iter().any(|m| is_system_mount(m));
    Drive {
        path: jstr(node, "name"),
        size: ju64(node, "size"),
        model: jstr(node, "model"),
        transport: parent
            .map(|p| p.transport.clone())
            .unwrap_or_else(|| jstr(node, "tran")),
        removable: parent
            .map(|p| p.removable)
            .unwrap_or_else(|| jbool(node, "rm")),
        readonly: jbool(node, "ro"),
        is_partition,
        label: jstr(node, "label"),
        fstype: jstr(node, "fstype"),
        mounts,
        system,
    }
}

/// List whole disks (and optionally their partitions).
pub fn list(include_partitions: bool) -> Result<Vec<Drive>, String> {
    let json = lsblk_json()?;
    let mut drives = Vec::new();
    for node in json["blockdevices"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        if jstr(node, "type") != "disk" {
            continue;
        }
        let name = jstr(node, "name");
        if name.starts_with("/dev/zram") || name.starts_with("/dev/ram") {
            continue;
        }
        let disk = make_drive(node, false, None);
        if disk.size == 0 {
            continue; // empty card-reader slot
        }
        if include_partitions {
            let mut parts = Vec::new();
            if let Some(children) = node.get("children").and_then(Value::as_array) {
                for c in children.iter().filter(|c| jstr(c, "type") == "part") {
                    parts.push(make_drive(c, true, Some(&disk)));
                }
            }
            drives.push(disk);
            drives.extend(parts);
        } else {
            drives.push(disk);
        }
    }
    Ok(drives)
}

/// The device itself plus every child node (partitions, LVM, crypt...).
pub fn device_nodes(dev: &str) -> Vec<String> {
    let mut nodes: Vec<String> = Command::new("lsblk")
        .args(["-nrpo", "NAME", dev])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .collect()
        })
        .unwrap_or_default();
    if !nodes.iter().any(|n| n == dev) {
        nodes.push(dev.to_string());
    }
    nodes
}

fn unescape(s: &str) -> String {
    // /proc/mounts escapes space, tab, newline and backslash as \NNN (octal).
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..=i + 3].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') as u32 * 64
                + (b[i + 2] - b'0') as u32 * 8
                + (b[i + 3] - b'0') as u32;
            out.push(v as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `(source, mountpoint)` pairs from /proc/mounts.
pub fn proc_mounts() -> Vec<(String, String)> {
    fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((unescape(it.next()?), unescape(it.next()?)))
        })
        .collect()
}

/// Active swap devices/files from /proc/swaps.
pub fn swaps() -> Vec<String> {
    fs::read_to_string("/proc/swaps")
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next().map(unescape))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_mount_paths() {
        assert_eq!(unescape("/media/my\\040usb"), "/media/my usb");
        assert_eq!(unescape("/plain"), "/plain");
    }

    #[test]
    fn system_mounts() {
        assert!(is_system_mount("/"));
        assert!(is_system_mount("/boot/efi"));
        assert!(!is_system_mount("/media/dave/USB"));
    }
}
