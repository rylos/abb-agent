//! What a backup version contains: the disks and partitions described by the device spec that
//! the agent uploaded, and where their images are on the server.

use crate::server::{array, int, string};
use abb_proto::Value;
use serde_json::Value as Json;

pub struct Task {
    pub device_id: u64,
    pub task_id: u64,
    pub task_name: String,
    pub host_name: String,
    pub os_name: String,
    /// Unix time of the latest version, 0 if none.
    pub latest: u64,
}

impl Task {
    pub fn from(v: &Value) -> Task {
        let dev = v.get("device_info").cloned().unwrap_or(Value::Null);
        let latest = v.get("latest_restore_point").map_or(0, |p| int(p, "time_start"));
        Task {
            device_id: int(&dev, "device_id"),
            task_id: int(v, "task_id"),
            task_name: string(v, "task_name"),
            host_name: string(&dev, "host_name"),
            os_name: string(&dev, "os_name"),
            latest,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Partition {
    pub number: u64,
    pub offset: u64,
    pub length: u64,
    /// Mount path, alias or device name: what to call it.
    pub label: String,
    pub mount_path: String,
    /// Device on the original machine, e.g. "/dev/sda2".
    pub device: String,
    pub fs: String,
    /// GPT attribute bits as the agent reports them: 9 EFI system partition, 65 BIOS boot.
    pub attribute: u64,
    /// Not backed up (unsupported or excluded): restored empty.
    pub excluded: bool,
    /// The system is on it, also through LUKS or LVM: it has no mount path of its own then.
    pub system_drive: bool,
}

impl Partition {
    pub fn is_esp(&self) -> bool {
        self.attribute == 9
    }

    pub fn is_bios_boot(&self) -> bool {
        self.attribute == 65
    }

    /// Needed to boot: boot partitions and the volumes holding `/` or `/boot`.
    pub fn is_system(&self) -> bool {
        self.is_esp()
            || self.is_bios_boot()
            || self.system_drive
            || matches!(self.mount_path.as_str(), "/" | "/boot" | "/boot/efi" | "/efi")
    }
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub number: u64,
    /// Path on the server, e.g. "ActiveBackup_2026-10-20_141125/sda.img".
    pub image_path: String,
    pub object_id: u64,
    pub size: u64,
    pub sector_size: u64,
    pub gpt: bool,
    pub partitions: Vec<Partition>,
}

impl Disk {
    pub fn name(&self) -> String {
        self.image_path.rsplit('/').next().unwrap_or("").trim_end_matches(".img").to_string()
    }
}

pub struct Version {
    pub id: u64,
    pub time: u64,
    pub bootable: bool,
    pub disks: Vec<Disk>,
}

impl Version {
    /// Builds the versions of a `list_task_version` reply. Versions whose device spec is
    /// missing or unreadable are left out.
    pub fn list(resp: &Value) -> Vec<Version> {
        let specs = resp.get("device_specs");
        let mut out = Vec::new();
        for v in array(resp, "versions") {
            let id = int(v, "version_id");
            let spec = specs.and_then(|s| s.get(&id.to_string())).and_then(|b| match b {
                Value::Buffer(b) | Value::String(b) => serde_json::from_slice::<Json>(b).ok(),
                _ => None,
            });
            let Some(spec) = spec else { continue };
            let objects: Vec<(String, u64, u64)> = array(v, "object_list")
                .iter()
                .map(|o| (string(o, "file_path"), int(o, "object_id"), int(o, "file_size")))
                .collect();
            if let Some(disks) = disks(&spec, &objects) {
                let bootable = v.get("other_spec").is_none_or(|o| int(o, "is_bootable") == 1);
                out.push(Version { id, time: int(v, "time_start"), bootable, disks });
            }
        }
        out
    }
}

fn num(v: &Json) -> u64 {
    match v {
        Json::Number(n) => n.as_u64().unwrap_or(0),
        Json::String(s) => s.parse().unwrap_or(0),
        Json::Bool(b) => *b as u64,
        _ => 0,
    }
}

fn text(v: &Json) -> String {
    v.as_str().unwrap_or("").to_string()
}

/// Disks of a device spec file. `objects` are (file path, object id, size) of the version's
/// images.
fn disks(doc: &Json, objects: &[(String, u64, u64)]) -> Option<Vec<Disk>> {
    let spec = &doc["device_spec"];
    let images = spec["images"].as_array()?;
    let layout = spec["disk_layout"].as_object()?;
    let mut out = Vec::new();
    for (n, img) in images.iter().enumerate() {
        let name = text(&img["image_name"]);
        let (path, object_id, size) = objects.iter().find(|(p, _, _)| p.rsplit('/').next() == Some(&name))?.clone();
        let disk_image = doc["disk_images"].as_array().and_then(|a| a.iter().find(|d| text(&d["image_name"]) == name));
        let system_drive = |offset: u64| {
            let intervals = disk_image.and_then(|d| d["intervals"].as_array());
            intervals.is_some_and(|a| a.iter().any(|i| i["is_system_drive"].as_bool() == Some(true) && num(&i["disk_start"]) == offset))
        };
        let parts = layout.get(&n.to_string()).and_then(Json::as_array).cloned().unwrap_or_default();
        let mut partitions: Vec<Partition> = parts
            .iter()
            .map(|p| {
                let mount_path = text(&p["mount_path"]);
                let alias = text(&p["alias_name"]);
                let device = text(&p["device_name"]);
                let attribute = num(&p["attribute"]);
                Partition {
                    number: num(&p["partition_number"]),
                    offset: num(&p["offset"]),
                    length: num(&p["length"]),
                    label: if !mount_path.is_empty() {
                        mount_path.clone()
                    } else if attribute == 9 {
                        "EFI system partition".into()
                    } else if attribute == 65 {
                        "BIOS boot partition".into()
                    } else if !alias.is_empty() {
                        alias
                    } else {
                        device.clone()
                    },
                    mount_path,
                    device,
                    fs: text(&p["file_system"]),
                    attribute,
                    excluded: p["is_excluded"].as_bool().unwrap_or(false),
                    system_drive: system_drive(num(&p["offset"])),
                }
            })
            // An empty (or impossible) partition holds nothing to restore, and no partition table
            // can describe it.
            .filter(|p| p.length > 0 && p.offset.checked_add(p.length).is_some())
            .collect();
        partitions.sort_by_key(|p| p.offset);
        let sector_size = parts.first().map_or(512, |p| num(&p["bytes_per_sector"]).max(512));
        out.push(Disk {
            number: n as u64,
            image_path: path,
            object_id,
            size: size.max(num(&img["length"])),
            sector_size,
            gpt: disk_image
                .is_none_or(|d| !text(&d["disk_layout"]).eq_ignore_ascii_case("mbr")),
            partitions,
        });
    }
    out.sort_by_key(|d| d.name());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_partitions_left_out() {
        let doc = serde_json::json!({
            "device_spec": {
                "images": [{"image_name": "sda.img", "length": 1 << 30}],
                "disk_layout": {"0": [
                    {"partition_number": 1, "offset": 1048576, "length": 0, "bytes_per_sector": 512},
                    {"partition_number": 2, "offset": 2097152, "length": 1048576, "mount_path": "/"},
                    {"partition_number": 3, "offset": u64::MAX, "length": 1048576},
                ]},
            },
        });
        let disks = disks(&doc, &[("v/sda.img".into(), 1, 1 << 30)]).unwrap();
        assert_eq!(disks[0].partitions.iter().map(|p| p.number).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn a_system_inside_luks_is_a_system_volume() {
        let interval = |start: u64, root: bool| serde_json::json!({"disk_start": start.to_string(), "is_system_drive": root});
        let doc = |root: bool| {
            serde_json::json!({
                "device_spec": {
                    "images": [{"image_name": "sda.img", "length": 1 << 30}],
                    "disk_layout": {"0": [
                        {"partition_number": 1, "offset": "1048576", "length": "1048576", "attribute": 9},
                        {"partition_number": 2, "offset": "2097152", "length": "1048576", "attribute": 1, "file_system": "crypto_LUKS", "mount_path": ""},
                        {"partition_number": 3, "offset": "3145728", "length": "1048576", "attribute": 1, "file_system": "crypto_LUKS", "mount_path": ""},
                    ]},
                },
                "disk_images": [
                    {"image_name": "sdb.img", "intervals": [interval(3145728, true)]},
                    {"image_name": "sda.img", "intervals": [interval(0, false), interval(1048576, false), interval(2097152, root), interval(3145728, false)]},
                ],
            })
        };
        let system = |root: bool| -> Vec<u64> {
            let disks = disks(&doc(root), &[("v/sda.img".into(), 1, 1 << 30)]).unwrap();
            assert!(disks[0].gpt);
            disks[0].partitions.iter().filter(|p| p.is_system()).map(|p| p.number).collect()
        };
        assert_eq!(system(true), [1, 2]);
        // Not in the image as such, or a version made before: only the EFI system partition.
        assert_eq!(system(false), [1]);
    }
}
