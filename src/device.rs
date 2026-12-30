//! Find, mount and eject iPods with lsblk and udisksctl. Needs no root.
use crate::ipod::ffi;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Deserialize;
use std::ffi::{CStr, CString, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    /// Data partition, e.g. `/dev/sdb2`.
    pub partition: PathBuf,
    /// Whole disk, e.g. `/dev/sdb`.
    pub disk: PathBuf,
    pub label: String,
    pub mount: Option<PathBuf>,
    pub read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

const LSBLK_COLUMNS: &str = "PATH,PKNAME,LABEL,MOUNTPOINTS,RO,VENDOR,MODEL,FSTYPE,TYPE";

/// Connected iPods, mounted or not.
pub fn list() -> Result<Vec<Device>> {
    let json = run("lsblk", &["-J", "-b", "-o", LSBLK_COLUMNS])?;
    let mountinfo = std::fs::read("/proc/self/mountinfo").context("cannot read mountinfo")?;
    parse_lsblk(&json, &mountinfo)
}

/// Mount and return the mount point; returns the existing one if already mounted.
pub fn mount(device: &Device) -> Result<PathBuf> {
    if let Some(mount) = current(device)?.mount {
        return Ok(mount);
    }
    let partition = block_device(&device.partition)?;
    let result = run(
        "udisksctl",
        &["mount", "--no-user-interaction", "-b", partition],
    );
    // Ask lsblk where it went rather than parsing udisksctl's message. Someone
    // else (the desktop's automounter) may also have mounted it just now.
    match (current(device)?.mount, result) {
        (Some(mount), _) => Ok(mount),
        (None, Err(e)) => Err(e),
        (None, Ok(_)) => bail!("{partition} was mounted but its mount point cannot be found"),
    }
}

/// Flush, unmount and power off.
pub fn eject(device: &Device) -> Result<()> {
    let partition = block_device(&device.partition)?;
    let disk = block_device(&device.disk)?;
    if current(device)?.mount.is_some() {
        // Unmounting flushes, and fails if files are still open.
        run(
            "udisksctl",
            &["unmount", "--no-user-interaction", "-b", partition],
        )
        .context("cannot unmount the iPod; do not unplug it")?;
    }
    run(
        "udisksctl",
        &["power-off", "--no-user-interaction", "-b", disk],
    )
    .context("the iPod is unmounted but could not be powered off")?;
    Ok(())
}

pub fn space(mount: &Path) -> Result<Space> {
    let path = CString::new(mount.as_os_str().as_bytes()).context("path contains a NUL byte")?;
    let mut space = Space::default();
    let mut err = std::ptr::null_mut();
    // SAFETY: valid string and out-pointers; an error string is freed once.
    unsafe {
        if ffi::ws_statvfs(path.as_ptr(), &mut space.total, &mut space.free, &mut err) != 0 {
            return Ok(space);
        }
        if err.is_null() {
            bail!("cannot read the free space of {}", mount.display());
        }
        let message = CStr::from_ptr(err).to_string_lossy().into_owned();
        ffi::ws_string_free(err);
        Err(anyhow!("{message} ({})", mount.display()))
    }
}

/// The device as it is now.
fn current(device: &Device) -> Result<Device> {
    list()?
        .into_iter()
        .find(|d| d.partition == device.partition)
        .with_context(|| format!("the iPod at {} is gone", device.partition.display()))
}

fn block_device(path: &Path) -> Result<&str> {
    let name = path.to_str().context("device path is not UTF-8")?;
    ensure!(name.starts_with("/dev/"), "not a device: {name}");
    Ok(name)
}

/// Run a program (no shell) and return its standard output.
fn run(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    ensure!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[derive(Deserialize)]
struct Lsblk {
    blockdevices: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    path: String,
    #[serde(default)]
    pkname: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    mountpoints: Vec<Option<String>>,
    #[serde(default)]
    ro: serde_json::Value,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    fstype: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    children: Vec<Block>,
}

fn flatten(blocks: Vec<Block>, out: &mut Vec<Block>) {
    for mut block in blocks {
        let children = std::mem::take(&mut block.children);
        out.push(block);
        flatten(children, out);
    }
}

/// Pick the iPods out of `lsblk -J` output.
fn parse_lsblk(json: &str, mountinfo: &[u8]) -> Result<Vec<Device>> {
    let parsed: Lsblk = serde_json::from_str(json).context("unexpected output from lsblk")?;
    let mut blocks = Vec::new();
    flatten(parsed.blockdevices, &mut blocks);
    let base = |s: &str| s.strip_prefix("/dev/").unwrap_or(s).to_owned();

    let mut devices = Vec::new();
    for disk in &blocks {
        let is_ipod = disk.kind.as_deref() == Some("disk")
            && disk.model.as_deref().map(str::trim) == Some("iPod");
        if !is_ipod {
            continue;
        }
        for part in &blocks {
            let belongs = part.kind.as_deref() == Some("part")
                && part.pkname.as_deref().map(base) == Some(base(&disk.path))
                && part.fstype.as_deref() == Some("vfat");
            if !belongs {
                continue;
            }
            let mount = part
                .mountpoints
                .iter()
                .flatten()
                .find(|m| m.starts_with('/'))
                .map(PathBuf::from);
            let block_read_only =
                matches!(&part.ro, serde_json::Value::Bool(true)) || part.ro.as_str() == Some("1");
            devices.push(Device {
                partition: PathBuf::from(&part.path),
                disk: PathBuf::from(&disk.path),
                label: part.label.clone().unwrap_or_default(),
                read_only: block_read_only
                    || mount
                        .as_deref()
                        .is_some_and(|m| mounted_read_only(mountinfo, m)),
                mount,
            });
        }
    }
    Ok(devices)
}

/// Whether the mount at `mount` has the `ro` option. The kernel remounts a FAT
/// file system read-only on errors without the block device becoming read-only.
fn mounted_read_only(mountinfo: &[u8], mount: &Path) -> bool {
    let mut read_only = false;
    for line in mountinfo.split(|&b| b == b'\n') {
        let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
        if fields.len() < 7 || unescape(fields[4]).as_os_str() != mount.as_os_str() {
            continue;
        }
        let has_ro = |options: &[u8]| options.split(|&b| b == b',').any(|o| o == b"ro");
        // Per-mount options, and the superblock options after the "-" separator.
        let superblock = fields
            .iter()
            .position(|f| *f == b"-")
            .and_then(|i| fields.get(i + 3));
        // Later lines are mounted on top of earlier ones.
        read_only = has_ro(fields[5]) || superblock.is_some_and(|o| has_ro(o));
    }
    read_only
}

/// Decode the `\ooo` escapes of mountinfo (space, tab, newline, backslash).
fn unescape(field: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        let octal = field
            .get(i + 1..i + 4)
            .filter(|_| field[i] == b'\\')
            .and_then(|d| std::str::from_utf8(d).ok())
            .and_then(|d| u8::from_str_radix(d, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(field[i]);
                i += 1;
            }
        }
    }
    OsString::from_vec(out).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed real output of `lsblk -J -b -o PATH,...` with an iPod attached.
    fn sample(mountpoint: &str, ro: &str) -> String {
        format!(
            r#"{{"blockdevices": [
  {{"path":"/dev/sda","pkname":null,"label":null,"mountpoints":[null],"ro":false,"vendor":"ATA     ","model":"LITEON LCH-256V2S","fstype":null,"type":"disk"}},
  {{"path":"/dev/sda1","pkname":"sda","label":null,"mountpoints":["/boot/efi"],"ro":false,"vendor":null,"model":null,"fstype":"vfat","type":"part"}},
  {{"path":"/dev/sdb","pkname":null,"label":null,"mountpoints":[null],"ro":false,"vendor":"Apple   ","model":"iPod            ","fstype":null,"type":"disk"}},
  {{"path":"/dev/sdb1","pkname":"sdb","label":null,"mountpoints":[null],"ro":false,"vendor":null,"model":null,"fstype":null,"type":"part"}},
  {{"path":"/dev/sdb2","pkname":"sdb","label":"ALICE'S IPO","mountpoints":[{mountpoint}],"ro":{ro},"vendor":null,"model":null,"fstype":"vfat","type":"part"}},
  {{"path":"/dev/zram0","pkname":null,"label":null,"mountpoints":["[SWAP]"],"ro":false,"vendor":null,"model":null,"fstype":null,"type":"disk"}}
]}}"#
        )
    }

    #[test]
    fn finds_the_unmounted_ipod_and_nothing_else() {
        let devices = parse_lsblk(&sample("null", "false"), b"").unwrap();
        assert_eq!(
            devices,
            [Device {
                partition: "/dev/sdb2".into(),
                disk: "/dev/sdb".into(),
                label: "ALICE'S IPO".into(),
                mount: None,
                read_only: false,
            }]
        );
    }

    #[test]
    fn read_only_comes_from_the_mount_options() {
        let json = sample(r#""/media/u/ALICE'S IPO""#, "false");
        let info = |options: &str, superblock: &str| {
            format!(
                "25 1 8:3 / / rw,relatime shared:1 - ext4 /dev/sda3 rw\n\
                 90 25 8:18 / /media/u/ALICE'S\\040IPO {options} shared:2 - vfat /dev/sdb2 {superblock}\n"
            )
        };
        let read_only = |mountinfo: String| {
            let devices = parse_lsblk(&json, mountinfo.as_bytes()).unwrap();
            assert_eq!(
                devices[0].mount.as_deref(),
                Some(Path::new("/media/u/ALICE'S IPO"))
            );
            devices[0].read_only
        };
        assert!(!read_only(info(
            "rw,nosuid",
            "rw,uid=1000,errors=remount-ro"
        )));
        assert!(read_only(info("ro,nosuid", "rw")));
        assert!(read_only(info("rw", "ro,uid=1000")));
    }

    #[test]
    fn read_only_block_device_and_tree_output() {
        let devices = parse_lsblk(&sample("null", "true"), b"").unwrap();
        assert!(devices[0].read_only);
        let tree = r#"{"blockdevices":[{"path":"/dev/sdc","model":"iPod","type":"disk","children":[
            {"path":"/dev/sdc1","pkname":"/dev/sdc","fstype":"vfat","type":"part","ro":"0"}]}]}"#;
        let devices = parse_lsblk(tree, b"").unwrap();
        assert_eq!(devices[0].partition, Path::new("/dev/sdc1"));
        assert!(!devices[0].read_only);
        assert_eq!(devices[0].label, "");
    }

    #[test]
    fn disks_without_a_vfat_partition_are_ignored() {
        let json = r#"{"blockdevices":[
            {"path":"/dev/sdc","model":"iPod","type":"disk"},
            {"path":"/dev/sdc1","pkname":"sdc","fstype":"hfsplus","type":"part"}]}"#;
        assert!(parse_lsblk(json, b"").unwrap().is_empty());
        assert!(parse_lsblk("not json", b"").is_err());
    }

    #[test]
    fn decodes_mountinfo_escapes() {
        assert_eq!(unescape(br"/a\040b\011c\134d"), Path::new("/a b\tc\\d"));
        assert_eq!(unescape(br"/trailing\04"), Path::new(r"/trailing\04"));
    }

    #[test]
    fn space_of_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let s = space(dir.path()).unwrap();
        assert!(s.total >= s.free && s.total > 0);
        assert!(space(&dir.path().join("missing")).is_err());
    }
}
