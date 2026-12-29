use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::registries::Registries;

/// Per-machine settings, stored as `config.toml` in the machine directory.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub cpus: u8,
    pub memory_mib: u32,
    pub disk_gib: u64,
    /// "docker" or "podman"; both serve the Docker API on the host socket.
    pub engine: String,
    /// Image reference this machine was created from, and the cached image it boots.
    pub image: String,
    pub image_id: String,
    /// Download newer images for `image` in the background; the next start uses them.
    #[serde(default = "default_true")]
    pub auto_upgrade: bool,
    /// Run x86 (amd64 and i386) programs and images through FEX.
    #[cfg(feature = "x86-emulation")]
    #[serde(default = "default_true")]
    pub x86_emulation: bool,
    /// Host directories shared into the guest at the same path.
    #[serde(default = "default_mounts")]
    pub mounts: Vec<Mount>,
    /// virtio-fs DAX window per mount, in MiB (0 disables DAX). With DAX, file
    /// pages read through a mount stay in the macOS page cache, not in guest RAM.
    /// Each GiB of window costs the guest about 16 MiB of page metadata.
    #[serde(default = "default_dax")]
    pub dax_mib: u64,
    #[serde(default)]
    pub memory: MemoryConfig,
    /// Publish ports bound to all addresses in the guest (`-p 8080:80`) on all of the
    /// Mac's addresses too. Off by default: they're published on 127.0.0.1 only.
    #[serde(default)]
    pub expose_all: bool,
    /// Extra CA certificates, registry mirrors and insecure registries.
    #[serde(default, skip_serializing_if = "Registries::is_empty")]
    pub registries: Registries,
    /// Path to gvproxy; found automatically when unset.
    #[serde(default)]
    pub gvproxy: Option<String>,
    /// libkrun log level, 0 (off) to 5 (trace).
    #[serde(default = "default_log_level")]
    pub log_level: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Mount {
    pub host: String,
    #[serde(default)]
    pub read_only: bool,
}

/// How guest memory is given back to macOS. The defaults are the best measured
/// combination: REPLACE for 2 MiB blocks, MADV_FREE_REUSABLE for smaller ones,
/// order-2 (16 KiB) free page reports, and periodic proactive reclaim+compaction.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct MemoryConfig {
    /// "replace" or "default".
    pub free_page_reporting: String,
    /// "reusable" or "free".
    pub small_release: String,
    /// Guest page_reporting_order (0 = 4 KiB pages, 2 = 16 KiB, 9 = 2 MiB).
    pub report_order: u32,
    /// Run memory.reclaim + compaction in the guest every `reclaim_interval` seconds.
    pub reclaim: bool,
    pub reclaim_interval: u32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        MemoryConfig {
            free_page_reporting: "replace".into(),
            small_release: "reusable".into(),
            report_order: 2,
            reclaim: true,
            reclaim_interval: 30,
        }
    }
}

fn default_mounts() -> Vec<Mount> {
    ["/Users", "/private/tmp", "/private/var/folders"]
        .iter()
        .map(|h| Mount { host: h.to_string(), read_only: false })
        .collect()
}
fn default_true() -> bool {
    true
}
fn default_dax() -> u64 {
    512
}
fn default_log_level() -> u32 {
    3
}

impl Config {
    pub fn new(cpus: u8, memory_mib: u32, disk_gib: u64, engine: &str, image: &str, image_id: &str) -> Self {
        Config {
            cpus,
            memory_mib,
            disk_gib,
            engine: engine.into(),
            image: image.into(),
            image_id: image_id.into(),
            auto_upgrade: true,
            #[cfg(feature = "x86-emulation")]
            x86_emulation: true,
            mounts: default_mounts(),
            dax_mib: default_dax(),
            memory: MemoryConfig::default(),
            expose_all: false,
            registries: Registries::default(),
            gvproxy: None,
            log_level: default_log_level(),
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let s = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let c: Config = toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?;
        if c.engine != "docker" && c.engine != "podman" {
            bail!("engine must be docker or podman, not {:?}", c.engine);
        }
        Ok(c)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    #[cfg(feature = "x86-emulation")]
    fn x86(&self) -> bool {
        self.x86_emulation
    }
    #[cfg(not(feature = "x86-emulation"))]
    fn x86(&self) -> bool {
        false
    }

    /// The settings the guest reads at boot (sourced by /sbin/lwm-init).
    pub fn guest_env(&self, name: &str) -> String {
        let mounts: Vec<String> = self
            .mounts
            .iter()
            .enumerate()
            .map(|(i, m)| format!("m{i}:{}", m.host))
            .collect();
        format!(
            "ENGINE={}\nHOSTNAME=lwm-{}\nREPORT_ORDER={}\nRECLAIM={}\nRECLAIM_INTERVAL={}\nX86={}\nHOST_MOUNTS=\"{}\"\n",
            self.engine,
            name,
            self.memory.report_order,
            if self.memory.reclaim { 1 } else { 0 },
            self.memory.reclaim_interval,
            if self.x86() { 1 } else { 0 },
            mounts.join(" ")
        )
    }
}

/// Where lwm keeps images and machines: $LWM_HOME, or ~/.local/share/lwm.
pub fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("LWM_HOME") {
        return PathBuf::from(h);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(".local/share/lwm")
}

pub struct Machine {
    pub name: String,
    pub dir: PathBuf,
}

impl Machine {
    pub fn new(name: &str) -> Result<Self> {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            bail!("machine names may contain only letters, digits, '-' and '_'");
        }
        Ok(Machine { name: name.into(), dir: home().join("machines").join(name) })
    }
    pub fn exists(&self) -> bool {
        self.config_path().exists()
    }
    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.toml")
    }
    pub fn config(&self) -> Result<Config> {
        if !self.exists() {
            bail!("machine {:?} does not exist; create it with `lwm init {}`", self.name, self.name);
        }
        Config::load(&self.config_path())
    }
    pub fn data_disk(&self) -> PathBuf {
        self.dir.join("data.img")
    }
    pub fn guest_config_dir(&self) -> PathBuf {
        self.dir.join("guest")
    }
    pub fn run_dir(&self) -> PathBuf {
        self.dir.join("run")
    }
    pub fn sock(&self, name: &str) -> PathBuf {
        self.run_dir().join(name)
    }
    pub fn docker_sock(&self) -> PathBuf {
        self.sock("docker.sock")
    }
    pub fn pid_file(&self) -> PathBuf {
        self.dir.join("lwm.pid")
    }
    pub fn log_file(&self) -> PathBuf {
        self.dir.join("lwm.log")
    }
    pub fn console_log(&self) -> PathBuf {
        self.dir.join("console.log")
    }

    /// True once the guest's init has started its vsock listeners. Connecting to a
    /// vsock port before the guest listens on it can wedge libkrun's vsock muxer,
    /// so nothing connects before this.
    pub fn guest_up(&self) -> bool {
        std::fs::read_to_string(self.console_log()).map(|s| s.contains("lwm: up")).unwrap_or(false)
    }

    /// PID of the running VM process, if any.
    pub fn pid(&self) -> Option<i32> {
        let pid: i32 = std::fs::read_to_string(self.pid_file()).ok()?.trim().parse().ok()?;
        if pid > 0 && unsafe { libc::kill(pid, 0) } == 0 {
            Some(pid)
        } else {
            None
        }
    }

    pub fn check_socket_paths(&self) -> Result<()> {
        // sockaddr_un.sun_path is 104 bytes on macOS
        let p = self.sock("gvproxy-api.sock");
        if p.as_os_str().len() >= 100 {
            bail!("socket path {} is too long for macOS; set LWM_HOME to a shorter directory", p.display());
        }
        Ok(())
    }
}

pub fn list_machines() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(home().join("machines"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().join("config.toml").exists())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::new(2, 2048, 20, "docker", "example.com/image:latest", "id")
    }

    #[cfg(feature = "x86-emulation")]
    #[test]
    fn x86_emulation_is_on_by_default() {
        let c = cfg();
        assert!(c.x86_emulation);
        assert!(c.guest_env("m").contains("\nX86=1\n"));
    }

    #[cfg(feature = "x86-emulation")]
    #[test]
    fn x86_emulation_can_be_turned_off() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        let c: Config = toml::from_str(&s.replace("x86_emulation = true", "x86_emulation = false")).unwrap();
        assert!(!c.x86_emulation);
        assert!(c.guest_env("m").contains("\nX86=0\n"));
    }

    #[cfg(feature = "x86-emulation")]
    #[test]
    fn configs_without_x86_emulation_turn_it_on() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        let old = s.replace("x86_emulation = true\n", "");
        assert_ne!(old, s);
        let c: Config = toml::from_str(&old).unwrap();
        assert!(c.x86_emulation);
        assert!(c.guest_env("m").contains("\nX86=1\n"));
    }

    #[cfg(not(feature = "x86-emulation"))]
    #[test]
    fn x86_emulation_needs_the_feature() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        assert!(!s.contains("x86_emulation"));
        // a config from an lwm built with the feature still loads
        let c: Config = toml::from_str(&format!("x86_emulation = true\n{s}")).unwrap();
        assert!(c.guest_env("m").contains("\nX86=0\n"));
    }
}
