//! `lwm df`: what takes up the machine's data disk.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use crate::config::Machine;
use crate::{engine_ready, guest, http};

/// The last API version before Docker and Podman replaced these fields. Both still serve it.
const DF: &str = "/v1.44/system/df";

/// Prints two numbers: the bytes used on the data disk, and those of the VM's own files
/// (the root layer, the one kept from the last upgrade, and /var/tmp).
const GUEST_DF: &str = "df -B1 --output=used /data | tail -n1; du -scxB1 /data/root /data/vartmp 2>/dev/null | tail -n1";

/// What the engine says it stores, in bytes.
#[derive(Debug, Default, PartialEq)]
struct Usage {
    images: (usize, u64),
    containers: (usize, u64),
    volumes: (usize, u64),
    build_cache: u64,
}

impl Usage {
    fn parse(body: &str) -> Result<Self> {
        let v: Value = serde_json::from_str(body)?;
        let list = |k: &str| v[k].as_array().map_or(&[][..], Vec::as_slice);
        // a size that the engine doesn't know is missing or -1
        let size = |v: &Value| v.as_i64().unwrap_or(0).max(0) as u64;
        Ok(Usage {
            // LayersSize counts a layer once, however many images share it
            images: (list("Images").len(), size(&v["LayersSize"])),
            containers: (list("Containers").len(), list("Containers").iter().map(|c| size(&c["SizeRw"])).sum()),
            volumes: (list("Volumes").len(), list("Volumes").iter().map(|x| size(&x["UsageData"]["Size"])).sum()),
            // shared records are layers of an image, which LayersSize has already
            build_cache: list("BuildCache").iter().filter(|b| b["Shared"] != true).map(|b| size(&b["Size"])).sum(),
        })
    }

    fn total(&self) -> u64 {
        self.images.1 + self.containers.1 + self.volumes.1 + self.build_cache
    }
}

/// The two numbers that GUEST_DF prints.
fn parse_guest(out: &str) -> Option<(u64, u64)> {
    let mut n = out.lines().map(|l| l.split_whitespace().next()?.parse().ok());
    Some((n.next()??, n.next()??))
}

/// What the data disk takes on the Mac, and its limit. It's sparse, so these are the
/// allocated blocks and the apparent size.
pub fn data_disk(m: &Machine) -> std::io::Result<(u64, u64)> {
    let f = std::fs::metadata(m.data_disk())?;
    Ok((f.blocks() * 512, f.len()))
}

pub fn human(bytes: u64) -> String {
    let mib = bytes as f64 / (1u64 << 20) as f64;
    if mib < 1024.0 {
        format!("{mib:.0} MiB")
    } else {
        format!("{:.1} GiB", mib / 1024.0)
    }
}

pub fn show(m: &Machine) -> Result<()> {
    m.config()?;
    let (disk, limit) = data_disk(m).context("reading the data disk")?;
    // guest_up first: connecting before the guest listens can wedge libkrun's vsock muxer
    if m.pid().is_none() || !m.guest_up() || !engine_ready(m) {
        bail!("{} isn't running, or its engine doesn't answer; see `lwm status {}`", m.name, m.name);
    }
    // the engine walks every volume, which takes a while when they hold many files
    let (code, body) = http::request(&m.docker_sock(), "GET", DF, None, Duration::from_secs(120))
        .context("asking the engine for its disk usage")?;
    if code != 200 {
        bail!("asking the engine for its disk usage: HTTP {code}: {}", body.trim());
    }
    let u = Usage::parse(&body).context("reading the engine's disk usage")?;
    let (_, out) = guest::exec_output(&m.sock("exec.sock"), GUEST_DF)?;
    let (used, own) = parse_guest(&out).with_context(|| format!("reading the VM's disk usage: {:?}", out.trim()))?;

    let row = |k: &str, b: u64, note: String| println!("{}", format!("{k:<16} {:>10}  {note}", human(b)).trim_end());
    row("Images", u.images.1, u.images.0.to_string());
    row("Containers", u.containers.1, u.containers.0.to_string());
    row("Volumes", u.volumes.1, u.volumes.0.to_string());
    row("Build cache", u.build_cache, String::new());
    row("VM's own files", own, String::new());
    // the engine leaves some things out, such as its metadata and layers that it unpacked twice
    row("Other", used.saturating_sub(u.total() + own), String::new());
    row("Total in the VM", used, String::new());
    row("On the Mac", disk, format!("limit {}", human(limit)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_usage() {
        // trimmed from Docker 29.10.2
        let u = Usage::parse(
            r#"{"LayersSize":103130668,"Images":[{"Size":103129813,"SharedSize":0}],
                "Containers":[{"SizeRw":7344128,"SizeRootFs":59150336},{"SizeRootFs":51814400}],
                "Volumes":[{"Name":"a","UsageData":{"RefCount":1,"Size":15728640}},{"Name":"b","UsageData":{"RefCount":-1,"Size":-1}}],
                "BuildCache":[{"Size":41966095,"Shared":true},{"Size":30793728,"Shared":false},{"Size":8192,"Shared":false}]}"#,
        )
        .unwrap();
        assert_eq!(
            u,
            Usage {
                images: (1, 103130668),
                containers: (2, 7344128),
                volumes: (2, 15728640),
                build_cache: 30801920,
            }
        );
        assert_eq!(u.total(), 157005356);
    }

    #[test]
    fn empty_engine() {
        // Docker sends null for an empty list, and Podman []
        for body in [
            r#"{"LayersSize":0,"Images":null,"Containers":null,"Volumes":null,"BuildCache":null}"#,
            r#"{"LayersSize":0,"Images":[],"Containers":[],"Volumes":[],"BuildCache":[]}"#,
        ] {
            assert_eq!(Usage::parse(body).unwrap(), Usage::default());
        }
    }

    #[test]
    fn guest_output() {
        assert_eq!(parse_guest("     Used\n"), None);
        assert_eq!(parse_guest("6442450944\n52428800\ttotal\n"), Some((6442450944, 52428800)));
        assert_eq!(parse_guest("6442450944\n"), None);
    }

    #[test]
    fn sizes() {
        assert_eq!(human(0), "0 MiB");
        assert_eq!(human(52428800), "50 MiB");
        assert_eq!(human(6442450944), "6.0 GiB");
    }
}
