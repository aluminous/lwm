use anyhow::{bail, Context, Result};
use serde::{de, Deserialize, Deserializer, Serialize};
use std::path::{Path, PathBuf};

use crate::process;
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
    /// "local" follows the Mac; otherwise an IANA name such as "UTC" or "Europe/Paris".
    #[serde(default = "default_timezone")]
    pub timezone: String,
    /// Trust the CAs that you or your administrator added to the Mac as trusted
    /// (keychain, MDM) in the VM too.
    #[serde(default = "default_true")]
    pub trust_mac_certs: bool,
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
    pub free_page_reporting: FreePageReporting,
    pub small_release: SmallRelease,
    /// Guest page_reporting_order (0 = 4 KiB pages, 2 = 16 KiB, 9 = 2 MiB).
    pub report_order: u32,
    /// Drop file cache that wasn't used lately, and compact, every `reclaim_interval` seconds.
    pub reclaim: bool,
    pub reclaim_interval: u32,
}

/// What libkrun does with 2 MiB blocks that the guest reports as free: swap them for
/// fresh memory, or the same as with smaller ones.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum FreePageReporting {
    Replace,
    Default,
}

/// How smaller free blocks go back to macOS: MADV_FREE_REUSABLE or MADV_FREE.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SmallRelease {
    Reusable,
    Free,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        MemoryConfig {
            free_page_reporting: FreePageReporting::Replace,
            small_release: SmallRelease::Reusable,
            report_order: 2,
            reclaim: true,
            reclaim_interval: 120,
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
fn default_timezone() -> String {
    "local".into()
}
fn default_dax() -> u64 {
    512
}
fn default_log_level() -> u32 {
    3
}

/// Whether `s` looks like an IANA timezone name. Strict because it reaches a guest shell.
fn valid_timezone(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_+-/".contains(&b))
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s.contains("//")
}

/// The timezone name in the target of macOS's /etc/localtime symlink,
/// e.g. /var/db/timezone/zoneinfo/Asia/Seoul.
fn timezone_from_path(path: &str) -> Option<&str> {
    let (_, name) = path.split_once("/zoneinfo/")?;
    valid_timezone(name).then_some(name)
}

/// The names of the settings in `T`, as serde knows them: its derived code passes them to
/// the deserializer.
fn settings<T: for<'de> Deserialize<'de>>() -> &'static [&'static str] {
    struct Names<'a>(&'a mut &'static [&'static str]);

    impl<'de> Deserializer<'de> for Names<'_> {
        type Error = de::value::Error;

        fn deserialize_struct<V: de::Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            v: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            *self.0 = fields;
            self.deserialize_any(v)
        }

        fn deserialize_any<V: de::Visitor<'de>>(self, _: V) -> std::result::Result<V::Value, Self::Error> {
            Err(de::Error::custom("this only gets the names"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf option unit
            unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
        }
    }

    let mut names: &'static [&'static str] = &[];
    let _ = T::deserialize(Names(&mut names));
    names
}

/// The settings in the text of a config.toml that do nothing, one message for each.
fn ignored_settings(text: &str) -> Vec<String> {
    let Ok(top) = text.parse::<toml::Table>() else { return vec![] }; // Config::load says why
    let table = |key: &str| top.get(key).and_then(|v| v.as_table());
    let mounts = top.get("mounts").and_then(|v| v.as_array()).into_iter().flatten();
    // each table, the settings it can have, and the words for "in it" and for moving there
    let mut tables = vec![
        (Some(&top), settings::<Config>(), "", "above the first [table]"),
        (table("memory"), settings::<MemoryConfig>(), " in [memory]", "to [memory]"),
        (table("registries"), settings::<Registries>(), " in [registries]", "to [registries]"),
    ];
    tables.extend(mounts.map(|m| (m.as_table(), settings::<Mount>(), " in [[mounts]]", "to [[mounts]]")));

    let mut out = Vec::new();
    for (table, known, here, _) in &tables {
        for (key, value) in table.iter().flat_map(|t| t.iter()).filter(|(k, _)| !known.contains(&k.as_str())) {
            let place = tables.iter().find(|(_, known, ..)| known.contains(&key.as_str()));
            if let Some((.., there)) = place {
                out.push(format!("{key}{here} does nothing; move it {there}"));
            } else if key != "x86_emulation" {
                out.push(format!("there is no setting {key}{here}"));
            } else if value.as_bool() != Some(false) {
                out.push("x86_emulation does nothing, because this lwm was built without that feature".into());
            }
        }
    }
    out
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
            timezone: default_timezone(),
            trust_mac_certs: true,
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
        if !valid_timezone(&c.timezone) {
            bail!("timezone must be \"local\" or a name such as \"UTC\" or \"Europe/Paris\", not {:?}", c.timezone);
        }
        Ok(c)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    /// Fails if a shared folder's path can't reach the guest: lwm-init gets the paths in a
    /// shell string, separated by spaces.
    pub fn check_mounts(&self) -> Result<()> {
        for m in &self.mounts {
            let bad = |c: &char| c.is_whitespace() || c.is_control() || "\"\\$`*?[".contains(*c);
            if let Some(c) = m.host.chars().find(bad) {
                let c = if c == ' ' { "a space".to_string() } else { format!("{c:?}") };
                bail!("can't share {:?}, because its path has {c} in it; share a folder above it, or rename it", m.host);
            }
        }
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

    /// The timezone the guest should be in now; None if the Mac's can't be determined.
    pub fn effective_timezone(&self) -> Option<String> {
        if self.timezone != "local" {
            return Some(self.timezone.clone());
        }
        let target = std::fs::read_link("/etc/localtime").ok()?;
        timezone_from_path(target.to_str()?).map(String::from)
    }

    /// The settings the guest reads at boot (sourced by /sbin/lwm-init).
    /// `timezone` is the effective one; the caller keeps it to notice later changes.
    pub fn guest_env(&self, name: &str, timezone: Option<&str>) -> String {
        let mounts: Vec<String> = self
            .mounts
            .iter()
            .enumerate()
            .map(|(i, m)| format!("m{i}:{}", m.host))
            .collect();
        format!(
            "ENGINE={}\nHOSTNAME=lwm-{}\nREPORT_ORDER={}\nRECLAIM={}\nRECLAIM_INTERVAL={}\nX86={}\nTIMEZONE={}\nHOST_MOUNTS=\"{}\"\n",
            self.engine,
            name,
            self.memory.report_order,
            if self.memory.reclaim { 1 } else { 0 },
            self.memory.reclaim_interval,
            if self.x86() { 1 } else { 0 },
            timezone.unwrap_or_default(),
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
    /// The settings in config.toml that do nothing, one message for each.
    pub fn ignored_settings(&self) -> Vec<String> {
        std::fs::read_to_string(self.config_path()).map(|s| ignored_settings(&s)).unwrap_or_default()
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
    /// What the forwarder published on the Mac: `forward::Ports`.
    pub fn ports_file(&self) -> PathBuf {
        self.sock("ports.json")
    }
    pub fn pid_file(&self) -> PathBuf {
        self.dir.join("lwm.pid")
    }
    pub fn log_file(&self) -> PathBuf {
        self.dir.join("lwm.log")
    }
    /// The log of the boot before this one.
    pub fn old_log_file(&self) -> PathBuf {
        self.dir.join("lwm.log.old")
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

    /// PID of the running VM process (`lwm __run NAME`), if any. The PID file stays
    /// behind when the VM exits, so its number may belong to another program by now.
    pub fn pid(&self) -> Option<i32> {
        process::from_pid_file(&self.pid_file(), |args| {
            // any case: on most Macs, `lwm start Dev` and `lwm start dev` are one machine
            matches!(args, [_, run, name] if run == "__run" && name.eq_ignore_ascii_case(&self.name))
        })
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

    #[test]
    fn a_pid_file_counts_only_for_this_machines_vm() {
        let dir = std::env::temp_dir().join(format!("lwm-pid-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let m = |name: &str| Machine { name: name.into(), dir: dir.clone() };
        assert_eq!(m("dev").pid(), None);

        // this test: running, but not a VM
        std::fs::write(m("dev").pid_file(), std::process::id().to_string()).unwrap();
        assert_eq!(m("dev").pid(), None);

        let mut vm = process::tests::spawn_with_args(&dir, &["__run", "dev"]);
        let pid = vm.id() as i32;
        std::fs::write(m("dev").pid_file(), pid.to_string()).unwrap();
        assert_eq!(m("dev").pid(), Some(pid));
        assert_eq!(m("Dev").pid(), Some(pid));
        assert_eq!(m("other").pid(), None);

        vm.kill().unwrap();
        vm.wait().unwrap();
        assert_eq!(m("dev").pid(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_config_has_no_ignored_settings() {
        let mut c = cfg();
        c.gvproxy = Some("/opt/gvproxy".into());
        c.registries.ca_certs.push("/ca.pem".into());
        c.registries.insecure.push("reg.local".into());
        c.registries.mirrors.insert("docker.io".into(), vec!["m.corp".into()]);
        assert!(ignored_settings(&toml::to_string_pretty(&c).unwrap()).is_empty());
    }

    #[test]
    fn ignored_settings_are_named() {
        let t = "reclaim = false\ntimezon = \"UTC\"\n\
                 [[mounts]]\nhost = \"/a\"\n[[mounts]]\nhost = \"/b\"\nreadonly = true\n\
                 [memory]\nreclaim = true\ntrust_mac_certs = false\n\
                 [registries]\nmirror = 1\n[registries.mirrors]\n\"any.host\" = []\n";
        assert_eq!(
            ignored_settings(t),
            [
                "reclaim does nothing; move it to [memory]",
                "there is no setting timezon",
                "trust_mac_certs in [memory] does nothing; move it above the first [table]",
                "there is no setting mirror in [registries]",
                "there is no setting readonly in [[mounts]]",
            ]
        );
    }

    #[test]
    fn memory_modes_are_checked() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        assert!(s.contains("free_page_reporting = \"replace\"\nsmall_release = \"reusable\"\n"));
        let load = |mode: &str| toml::from_str::<Config>(&s.replace("\"replace\"", mode));
        assert_eq!(load("\"default\"").unwrap().memory.free_page_reporting, FreePageReporting::Default);
        assert!(load("\"replce\"").unwrap_err().to_string().contains("expected `replace` or `default`"));
    }

    #[test]
    fn mounts_that_the_guest_cannot_get_are_refused() {
        let check = |host: &str| {
            let mut c = cfg();
            c.mounts.push(Mount { host: host.into(), read_only: false });
            c.check_mounts()
        };
        cfg().check_mounts().unwrap();
        for ok in ["/Volumes/Disk", "/Volumes/사진", "/srv/a-b_c.d,e:f(1)'2'"] {
            check(ok).unwrap();
        }
        let e = check("/Volumes/My Disk").unwrap_err().to_string();
        assert!(e.contains("\"/Volumes/My Disk\", because its path has a space in it"), "{e}");
        for bad in ["/a\tb", "/a\nb", "/a\"b", "/a$b", "/a`b`", "/a\\b", "/a*", "/a?", "/a[b]"] {
            assert!(check(bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(feature = "x86-emulation")]
    #[test]
    fn x86_emulation_is_on_by_default() {
        let c = cfg();
        assert!(c.x86_emulation);
        assert!(c.guest_env("m", None).contains("\nX86=1\n"));
    }

    #[cfg(feature = "x86-emulation")]
    #[test]
    fn x86_emulation_can_be_turned_off() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        let c: Config = toml::from_str(&s.replace("x86_emulation = true", "x86_emulation = false")).unwrap();
        assert!(!c.x86_emulation);
        assert!(c.guest_env("m", None).contains("\nX86=0\n"));
    }

    #[cfg(feature = "x86-emulation")]
    #[test]
    fn configs_without_x86_emulation_turn_it_on() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        let old = s.replace("x86_emulation = true\n", "");
        assert_ne!(old, s);
        let c: Config = toml::from_str(&old).unwrap();
        assert!(c.x86_emulation);
        assert!(c.guest_env("m", None).contains("\nX86=1\n"));
    }

    #[test]
    fn configs_without_timezone_follow_the_mac() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        let old = s.replace("timezone = \"local\"\n", "");
        assert_ne!(old, s);
        let c: Config = toml::from_str(&old).unwrap();
        assert_eq!(c.timezone, "local");
    }

    #[test]
    fn configs_without_trust_mac_certs_turn_it_on() {
        assert!(cfg().trust_mac_certs);
        let s = toml::to_string_pretty(&cfg()).unwrap();
        let old = s.replace("trust_mac_certs = true\n", "");
        assert_ne!(old, s);
        let c: Config = toml::from_str(&old).unwrap();
        assert!(c.trust_mac_certs);
    }

    #[test]
    fn trust_mac_certs_can_be_turned_off() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        let c: Config = toml::from_str(&s.replace("trust_mac_certs = true", "trust_mac_certs = false")).unwrap();
        assert!(!c.trust_mac_certs);
    }

    #[test]
    fn a_set_timezone_is_used_as_is() {
        let c = Config { timezone: "Europe/Paris".into(), ..cfg() };
        assert_eq!(c.effective_timezone().as_deref(), Some("Europe/Paris"));
    }

    #[test]
    fn guest_env_has_the_timezone() {
        assert!(cfg().guest_env("m", Some("Asia/Seoul")).contains("\nTIMEZONE=Asia/Seoul\n"));
        assert!(cfg().guest_env("m", None).contains("\nTIMEZONE=\n"));
    }

    #[test]
    fn timezone_names() {
        for ok in ["UTC", "Europe/Paris", "America/Argentina/Buenos_Aires", "Etc/GMT+9", "America/Port-au-Prince"] {
            assert!(valid_timezone(ok), "{ok}");
        }
        for bad in ["", "/UTC", "Europe/", "Europe//Paris", "../etc/passwd", "UTC;reboot", "$(reboot)", "a b", "UTC\n", "é"] {
            assert!(!valid_timezone(bad), "{bad:?}");
        }
    }

    #[test]
    fn timezone_from_localtime_link() {
        assert_eq!(timezone_from_path("/var/db/timezone/zoneinfo/Asia/Seoul"), Some("Asia/Seoul"));
        assert_eq!(timezone_from_path("/usr/share/zoneinfo/UTC"), Some("UTC"));
        assert_eq!(timezone_from_path("/var/db/timezone/zoneinfo/"), None);
        assert_eq!(timezone_from_path("/var/db/timezone/zoneinfo/a b"), None);
        assert_eq!(timezone_from_path("/some/file"), None);
    }

    #[test]
    fn load_rejects_a_bad_timezone() {
        let path = std::env::temp_dir().join(format!("lwm-timezone-test-{}.toml", std::process::id()));
        Config { timezone: "UTC; reboot".into(), ..cfg() }.save(&path).unwrap();
        let r = Config::load(&path);
        let _ = std::fs::remove_file(&path);
        assert!(r.unwrap_err().to_string().contains("timezone must be"));
    }

    #[cfg(not(feature = "x86-emulation"))]
    #[test]
    fn x86_emulation_needs_the_feature() {
        let s = toml::to_string_pretty(&cfg()).unwrap();
        assert!(!s.contains("x86_emulation"));
        // a config from an lwm built with the feature still loads
        let c: Config = toml::from_str(&format!("x86_emulation = true\n{s}")).unwrap();
        assert!(c.guest_env("m", None).contains("\nX86=0\n"));
        assert_eq!(ignored_settings("x86_emulation = true").len(), 1);
        assert!(ignored_settings("x86_emulation = false").is_empty());
    }
}
