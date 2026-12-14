//! Registry settings: extra CA certificates, mirrors and insecure registries.
//!
//! lwm turns `[registries]` into files under the machine's guest config directory
//! (`guest/etc/...`, shared into the VM). At boot the guest copies that tree over
//! `/etc` and removes whatever it copied on the previous boot first.
//!
//! - CA certificates go into the system trust store, which dockerd, podman, curl
//!   and containers built from the guest all use.
//! - Docker (containerd image store) gets `/etc/docker/certs.d/<registry>/hosts.toml`,
//!   which works for any registry, not just Docker Hub, plus `insecure-registries`
//!   in `daemon.json`.
//! - Podman gets `/etc/containers/registries.conf.d/50-lwm.conf`.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Registries {
    /// PEM files on the Mac to trust in the guest, e.g. a corporate root CA.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ca_certs: Vec<String>,
    /// Registries reached over plain HTTP or with an untrusted certificate.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub insecure: Vec<String>,
    /// Pulls from a registry (key) try these mirrors first, in order, then the
    /// registry itself. A mirror is `host[:port][/namespace]`, optionally with
    /// `https://` or `http://`. Keys are registry hosts such as `docker.io`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mirrors: BTreeMap<String, Vec<String>>,
}

/// A mirror, split into its scheme, host and optional namespace path.
#[derive(Debug, PartialEq)]
struct Mirror {
    http: bool,
    host: String,
    path: String,
}

fn parse_mirror(s: &str) -> Result<Mirror> {
    let (http, rest) = if let Some(r) = s.strip_prefix("http://") {
        (true, r)
    } else {
        (false, s.strip_prefix("https://").unwrap_or(s))
    };
    let rest = rest.trim_end_matches('/');
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, p.strip_prefix("v2/").unwrap_or(p)),
        None => (rest, ""),
    };
    if host.is_empty() || host.contains(char::is_whitespace) || s.contains('"') {
        bail!("invalid mirror {s:?}: expected host[:port][/namespace]");
    }
    Ok(Mirror { http, host: host.to_string(), path: path.trim_matches('/').to_string() })
}

fn check_registry(r: &str) -> Result<()> {
    if r.is_empty() || r.contains(['/', '"', ' ']) || r.contains("..") {
        bail!("invalid registry {r:?}: expected a host such as docker.io or ghcr.io");
    }
    Ok(())
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(rest),
        None => PathBuf::from(p),
    }
}

fn toml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Registries {
    pub fn is_empty(&self) -> bool {
        self == &Registries::default()
    }

    /// The upstream endpoint for a registry key, as containerd names it.
    fn server(registry: &str) -> String {
        match registry {
            "docker.io" => "https://registry-1.docker.io".into(),
            r => format!("https://{r}"),
        }
    }

    fn is_insecure(&self, host: &str) -> bool {
        self.insecure.iter().any(|i| i == host)
    }

    /// containerd hosts.toml for one registry.
    fn hosts_toml(&self, registry: &str, mirrors: &[Mirror]) -> String {
        let mut s = format!("server = {}\n", toml_str(&Self::server(registry)));
        for m in mirrors {
            let scheme = if m.http { "http" } else { "https" };
            if m.path.is_empty() {
                s += &format!("\n[host.{}]\n", toml_str(&format!("{scheme}://{}", m.host)));
            } else {
                // a namespace on the mirror (e.g. a Harbor proxy-cache project)
                s += &format!("\n[host.{}]\n", toml_str(&format!("{scheme}://{}/v2/{}", m.host, m.path)));
                s += "  override_path = true\n";
            }
            s += "  capabilities = [\"pull\", \"resolve\"]\n";
            if self.is_insecure(&m.host) {
                s += "  skip_verify = true\n";
            }
        }
        s
    }

    fn registries_conf(&self, mirrors: &BTreeMap<String, Vec<Mirror>>) -> String {
        let mut s = String::from("# written by lwm from [registries] in config.toml\n");
        let mut done = Vec::new();
        for (r, ms) in mirrors {
            s += &format!("\n[[registry]]\nprefix = {0}\nlocation = {0}\n", toml_str(r));
            if self.is_insecure(r) {
                s += "insecure = true\n";
            }
            for m in ms {
                let loc = if m.path.is_empty() { m.host.clone() } else { format!("{}/{}", m.host, m.path) };
                s += &format!("[[registry.mirror]]\nlocation = {}\n", toml_str(&loc));
                if m.http || self.is_insecure(&m.host) {
                    s += "insecure = true\n";
                }
            }
            done.push(r.clone());
        }
        for i in self.insecure.iter().filter(|i| !done.contains(i)) {
            s += &format!("\n[[registry]]\nlocation = {}\ninsecure = true\n", toml_str(i));
        }
        s
    }

    /// Check the settings and write the guest's files under `etc` (replacing it).
    pub fn write(&self, engine: &str, etc: &Path) -> Result<()> {
        if etc.exists() {
            std::fs::remove_dir_all(etc)?;
        }
        if self.is_empty() {
            return Ok(());
        }
        for r in self.insecure.iter().chain(self.mirrors.keys()) {
            check_registry(r)?;
        }
        let mut mirrors = BTreeMap::new();
        for (r, list) in &self.mirrors {
            let ms = list.iter().map(|m| parse_mirror(m)).collect::<Result<Vec<_>>>()?;
            mirrors.insert(r.clone(), ms);
        }

        let write = |rel: &str, body: &[u8]| -> Result<()> {
            let p = etc.join(rel);
            std::fs::create_dir_all(p.parent().unwrap())?;
            std::fs::write(&p, body).with_context(|| format!("writing {}", p.display()))
        };
        for (i, c) in self.ca_certs.iter().enumerate() {
            let pem = std::fs::read(expand(c)).with_context(|| format!("reading CA certificate {c}"))?;
            if !String::from_utf8_lossy(&pem).contains("-----BEGIN CERTIFICATE-----") {
                bail!("{c} is not a PEM certificate");
            }
            write(&format!("pki/ca-trust/source/anchors/lwm-{i}.crt"), &pem)?;
        }
        match engine {
            "podman" => write("containers/registries.conf.d/50-lwm.conf", self.registries_conf(&mirrors).as_bytes())?,
            _ => {
                for (r, ms) in &mirrors {
                    write(&format!("docker/certs.d/{r}/hosts.toml"), self.hosts_toml(r, ms).as_bytes())?;
                }
                if !self.insecure.is_empty() {
                    let j = serde_json::json!({ "insecure-registries": self.insecure });
                    write("docker/daemon.json", serde_json::to_string_pretty(&j)?.as_bytes())?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors() {
        assert_eq!(
            parse_mirror("https://harbor.corp/v2/ghcr-proxy/").unwrap(),
            Mirror { http: false, host: "harbor.corp".into(), path: "ghcr-proxy".into() }
        );
        assert_eq!(
            parse_mirror("http://10.0.0.5:5000").unwrap(),
            Mirror { http: true, host: "10.0.0.5:5000".into(), path: "".into() }
        );
        assert!(parse_mirror("https:///x").is_err());
    }

    #[test]
    fn hosts_toml() {
        let r = Registries { insecure: vec!["10.0.0.5:5000".into()], ..Default::default() };
        let ms = vec![parse_mirror("10.0.0.5:5000").unwrap(), parse_mirror("harbor.corp/hub").unwrap()];
        let t = r.hosts_toml("docker.io", &ms);
        assert!(t.starts_with("server = \"https://registry-1.docker.io\"\n"));
        assert!(t.contains("[host.\"https://10.0.0.5:5000\"]\n  capabilities = [\"pull\", \"resolve\"]\n  skip_verify = true\n"));
        assert!(t.contains("[host.\"https://harbor.corp/v2/hub\"]\n  override_path = true\n"));
        toml::from_str::<toml::Value>(&t).unwrap();
    }

    #[test]
    fn registries_conf() {
        let mut r = Registries { insecure: vec!["reg.local".into()], ..Default::default() };
        r.mirrors.insert("ghcr.io".into(), vec!["http://m.corp/ghcr".into()]);
        let ms = r.mirrors.iter().map(|(k, v)| (k.clone(), v.iter().map(|m| parse_mirror(m).unwrap()).collect())).collect();
        let t = r.registries_conf(&ms);
        toml::from_str::<toml::Value>(&t).unwrap();
        assert!(t.contains("prefix = \"ghcr.io\"\nlocation = \"ghcr.io\"\n[[registry.mirror]]\nlocation = \"m.corp/ghcr\"\ninsecure = true\n"));
        assert!(t.contains("location = \"reg.local\"\ninsecure = true\n"));
    }
}
