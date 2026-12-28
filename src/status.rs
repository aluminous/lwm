//! `lwm status`: one machine at a glance.

use anyhow::Result;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, SystemTime};

use crate::config::Machine;
use crate::{engine_ready, ports_doc, upgrade};

/// Print the machine's status. Returns whether its engine answers.
pub fn show(m: &Machine) -> Result<bool> {
    let cfg = m.config()?;
    let pid = m.pid();
    // guest_up first: connecting before the guest listens can wedge libkrun's vsock muxer
    let up = pid.is_some() && m.guest_up();
    let ready = up && engine_ready(m);
    let state = match (pid.is_some(), up, ready) {
        (false, ..) => "stopped",
        (_, false, _) => "starting",
        (.., false) => "running, but the engine doesn't answer",
        _ => "running",
    };

    let row = |k: &str, v: String| println!("{:<9} {v}", format!("{k}:"));
    row("Name", m.name.clone());
    row("State", state.into());
    if let Some(pid) = pid {
        row("PID", pid.to_string());
        // the VM process writes its pid file as it enters the VM
        let up = std::fs::metadata(m.pid_file()).and_then(|f| f.modified()).ok();
        if let Some(d) = up.and_then(|t| SystemTime::now().duration_since(t).ok()) {
            row("Uptime", uptime(d));
        }
    }
    row("Engine", cfg.engine.clone());
    row("CPUs", cfg.cpus.to_string());
    row(
        "Memory",
        match pid.and_then(footprint) {
            Some(b) => format!("{} MiB used on the Mac, {} MiB limit", b >> 20, cfg.memory_mib),
            None => format!("{} MiB limit", cfg.memory_mib),
        },
    );
    if let Ok(f) = std::fs::metadata(m.data_disk()) {
        // sparse: allocated blocks against the apparent size
        let gib = |b: u64| b as f64 / (1u64 << 30) as f64;
        row("Disk", format!("{:.1} GiB used, {:.0} GiB limit", gib(f.blocks() * 512), gib(f.len())));
    }
    row("Image", format!("{} ({})", upgrade::version(&cfg.image_id), cfg.image));
    if let Some(id) = upgrade::pending(m, &cfg) {
        row("Upgrade", format!("image {} is ready; the next start uses it", upgrade::version(&id)));
    }
    if pid.is_some() {
        let doc = ports_doc(m)?;
        let n = |k: &str| doc[k].as_array().map_or(0, Vec::len);
        let failed = match n("failed") {
            0 => String::new(),
            f => format!(", {f} FAILED (see `lwm ports {}`)", m.name),
        };
        row("Ports", format!("{} published{failed}", n("published")));
    }
    row("Socket", format!("unix://{}", m.docker_sock().display()));
    row("Config", m.config_path().display().to_string());
    Ok(ready)
}

fn uptime(d: Duration) -> String {
    let s = d.as_secs();
    let (days, h, m) = (s / 86400, s / 3600 % 24, s / 60 % 60);
    match (days, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) => format!("{m}m {}s", s % 60),
        (0, ..) => format!("{h}h {m}m"),
        _ => format!("{days}d {h}h"),
    }
}

/// Physical footprint of a process in bytes: what `top` and Activity Monitor show.
fn footprint(pid: i32) -> Option<u64> {
    let mut ri: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, &mut ri as *mut _ as *mut libc::rusage_info_t) };
    (r == 0).then_some(ri.ri_phys_footprint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptimes() {
        let f = |s| uptime(Duration::from_secs(s));
        assert_eq!(f(42), "42s");
        assert_eq!(f(125), "2m 5s");
        assert_eq!(f(3 * 3600 + 60), "3h 1m");
        assert_eq!(f(2 * 86400 + 3600), "2d 1h");
    }

    #[test]
    fn footprint_of_this_process() {
        assert!(footprint(std::process::id() as i32).unwrap() > 0);
    }
}
