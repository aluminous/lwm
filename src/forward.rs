//! Publish container ports on the host: follow the engine's container events and
//! keep gvproxy's forwarder in step with the ports containers publish (`-p 8080:80`).

use crate::http;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `ports.json`: what the forwarder publishes on the Mac, and what it couldn't (typically
/// because the port is taken). `lwm ports` and `lwm status` read it.
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Ports {
    pub published: Vec<Published>,
    pub failed: Vec<Published>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Published {
    pub proto: String,
    /// The address on the Mac, such as `127.0.0.1:8080`, or `:8080` for all addresses.
    pub host: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Ports {
    /// Empty before the forwarder has written the file.
    pub fn read(file: &Path) -> anyhow::Result<Self> {
        match std::fs::read(file) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(_) => Ok(Ports::default()),
        }
    }

    fn write(&self, file: &Path) -> anyhow::Result<()> {
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_string(self)?)?;
        std::fs::rename(&tmp, file)?;
        Ok(())
    }
}

pub const GUEST_IP: &str = "192.168.127.2";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Fwd {
    proto: String,
    local: String,
    port: u16,
    /// Published on the guest's loopback (`-p 127.0.0.1:...`): gvproxy can only reach
    /// the guest's own address, so a DNAT rule in the guest bridges the two.
    loopback: bool,
}

#[derive(Deserialize)]
struct Port {
    #[serde(rename = "IP", default)]
    ip: String,
    #[serde(rename = "PublicPort", default)]
    public: u16,
    #[serde(rename = "Type", default)]
    proto: String,
}

#[derive(Deserialize)]
struct Container {
    #[serde(rename = "Ports", default)]
    ports: Option<Vec<Port>>,
}

fn running_containers(engine: &Path) -> anyhow::Result<Vec<Container>> {
    let (code, body) = http::request(engine, "GET", "/containers/json", None, Duration::from_secs(10))?;
    if code != 200 {
        anyhow::bail!("listing containers: HTTP {code}");
    }
    Ok(serde_json::from_str(&body)?)
}

/// The ports to publish on the Mac for these containers.
fn wanted(containers: Vec<Container>, expose_all: bool) -> BTreeSet<Fwd> {
    let mut set = BTreeSet::new();
    for p in containers.into_iter().flat_map(|c| c.ports.unwrap_or_default()) {
        if p.public == 0 {
            continue;
        }
        // An unspecified address publishes on the Mac's loopback, or on every
        // address with expose_all (Docker's own behaviour).
        let local = match p.ip.as_str() {
            "" | "0.0.0.0" | "::" if expose_all => format!(":{}", p.public),
            "" | "0.0.0.0" | "::" => format!("127.0.0.1:{}", p.public),
            ip if ip.contains(':') => format!("[{ip}]:{}", p.public),
            ip => format!("{ip}:{}", p.public),
        };
        let proto = if p.proto.is_empty() { "tcp".into() } else { p.proto };
        let loopback = p.ip.starts_with("127.");
        if p.ip == "::1" {
            warn!("ports: {}/{proto} is published on ::1 only, which lwm can't forward", p.public);
            continue;
        }
        set.insert(Fwd { proto, local, port: p.public, loopback });
    }
    set
}

fn gv(gvapi: &Path, op: &str, body: String) -> anyhow::Result<()> {
    let (code, resp) = http::request(gvapi, "POST", &format!("/services/forwarder/{op}"), Some(&body), Duration::from_secs(10))?;
    if code != 200 {
        anyhow::bail!("{op}: HTTP {code}: {}", resp.trim());
    }
    Ok(())
}

pub struct Forwarder {
    engine: PathBuf,
    gvapi: PathBuf,
    exec: PathBuf,
    status: PathBuf,
    expose_all: bool,
    current: BTreeSet<Fwd>,
    failed: std::collections::BTreeMap<Fwd, String>,
}

impl Forwarder {
    /// `status` is where `Ports` go.
    pub fn new(engine: PathBuf, gvapi: PathBuf, exec: PathBuf, status: PathBuf, expose_all: bool) -> Self {
        Forwarder { engine, gvapi, exec, status, expose_all, current: BTreeSet::new(), failed: Default::default() }
    }

    fn write_status(&self) {
        let entry = |f: &Fwd, error: Option<&String>| Published {
            proto: f.proto.clone(),
            host: f.local.clone(),
            port: f.port,
            error: error.cloned(),
        };
        let ports = Ports {
            published: self.current.iter().map(|f| entry(f, None)).collect(),
            failed: self.failed.iter().map(|(f, e)| entry(f, Some(e))).collect(),
        };
        let _ = ports.write(&self.status);
    }

    fn loopback_rule(&self, f: &Fwd, add: bool) {
        let rule = format!(
            "-t nat {{}} PREROUTING -d {GUEST_IP} -p {} --dport {} -j DNAT --to-destination 127.0.0.1:{} -m comment --comment lwm",
            f.proto, f.port, f.port
        );
        let cmd = if add {
            format!(
                "sysctl -qw net.ipv4.conf.all.route_localnet=1; iptables {} 2>/dev/null || iptables {}",
                rule.replace("{}", "-C"),
                rule.replace("{}", "-I")
            )
        } else {
            format!("iptables {}", rule.replace("{}", "-D"))
        };
        match crate::guest::exec_output(&self.exec, &cmd) {
            Ok((0, _)) => {}
            Ok((c, out)) => warn!("ports: guest rule for {} {}: exit {c}: {}", f.proto, f.port, out.trim()),
            Err(e) => warn!("ports: guest rule: {e:#}"),
        }
    }

    fn reconcile(&mut self) {
        let want = match running_containers(&self.engine) {
            Ok(c) => wanted(c, self.expose_all),
            Err(e) => return warn!("ports: {e:#}"),
        };
        log::debug!("ports: want {want:?}, have {:?}", self.current);
        self.failed.retain(|f, _| want.contains(f));
        for f in self.current.difference(&want).cloned().collect::<Vec<_>>() {
            let body = serde_json::json!({"local": f.local, "protocol": f.proto}).to_string();
            match gv(&self.gvapi, "unexpose", body) {
                Ok(()) => info!("ports: unpublished {} {}", f.proto, f.local),
                Err(e) => warn!("ports: {e:#}"),
            }
            if f.loopback {
                self.loopback_rule(&f, false);
            }
            self.current.remove(&f);
        }
        for f in want.difference(&self.current).cloned().collect::<Vec<_>>() {
            let remote = format!("{GUEST_IP}:{}", f.port);
            let body = serde_json::json!({"local": f.local, "remote": remote, "protocol": f.proto}).to_string();
            if f.loopback {
                self.loopback_rule(&f, true);
            }
            match gv(&self.gvapi, "expose", body) {
                Ok(()) => {
                    info!("ports: published {} {} -> {remote}", f.proto, f.local);
                    self.failed.remove(&f);
                    self.current.insert(f);
                }
                // e.g. the port is already in use on the host; retried on the next event
                Err(e) => {
                    warn!("ports: {} {}: {e:#}", f.proto, f.local);
                    if f.loopback {
                        self.loopback_rule(&f, false);
                    }
                    let msg = format!("{e:#}");
                    let msg = msg.rsplit(": ").take(2).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(": ");
                    self.failed.insert(f, msg);
                }
            }
        }
        self.write_status();
    }

    /// Runs forever: reconcile on every container event, reconnecting when the engine restarts.
    ///
    /// The event stream is read on its own thread and never blocks: libkrun 1.x's vsock muxer
    /// stalled *every* guest connection while one host socket wasn't read, so doing the
    /// reconcile (which talks to the guest) inside the reader would deadlock.
    pub fn run(mut self) {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let engine = self.engine.clone();
        std::thread::spawn(move || {
            let filter = "/events?filters=%7B%22type%22%3A%5B%22container%22%5D%7D";
            loop {
                if http::request(&engine, "GET", "/_ping", None, Duration::from_secs(5)).ok().map(|r| r.0) == Some(200) {
                    let _ = tx.send(());
                    info!("ports: watching container events");
                    let res = http::stream_lines(&engine, filter, |line| {
                        log::debug!("ports: event {line}");
                        let ev: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
                        let action = ev["Action"].as_str().or(ev["status"].as_str()).unwrap_or("");
                        if !action.starts_with("exec_") && !action.starts_with("health_status") {
                            let _ = tx.send(());
                        }
                        true
                    });
                    if let Err(e) = res {
                        warn!("ports: event stream: {e:#}");
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
        while rx.recv().is_ok() {
            // coalesce a burst of events (create, attach, connect, start...) into one pass
            std::thread::sleep(Duration::from_millis(100));
            while rx.try_recv().is_ok() {}
            self.reconcile();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is published for a container with these ports, in the engine API's format:
    /// protocol, address on the Mac, port, and `(loopback)` for one that needs the DNAT rule.
    fn publish(ports: &str, expose_all: bool) -> Vec<String> {
        let containers = serde_json::from_str(&format!(r#"[{{"Id":"a","Ports":{ports}}}]"#)).unwrap();
        wanted(containers, expose_all)
            .iter()
            .map(|f| format!("{} {} {}{}", f.proto, f.local, f.port, if f.loopback { " (loopback)" } else { "" }))
            .collect()
    }

    #[test]
    fn all_addresses_mean_the_macs_loopback_unless_expose_all() {
        // Docker lists `-p 8080:80` once for IPv4 and once for IPv6
        let both = r#"[{"IP":"0.0.0.0","PrivatePort":80,"PublicPort":8080,"Type":"tcp"},
                         {"IP":"::","PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]"#;
        let empty = r#"[{"IP":"","PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]"#;
        for ports in [both, empty] {
            assert_eq!(publish(ports, false), ["tcp 127.0.0.1:8080 8080"]);
            assert_eq!(publish(ports, true), ["tcp :8080 8080"]);
        }
    }

    #[test]
    fn a_loopback_address_stays_on_loopback() {
        for expose_all in [false, true] {
            let ports = r#"[{"IP":"127.0.0.1","PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]"#;
            assert_eq!(publish(ports, expose_all), ["tcp 127.0.0.1:8080 8080 (loopback)"]);
            // lwm can't forward it
            let ports = r#"[{"IP":"::1","PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]"#;
            assert!(publish(ports, expose_all).is_empty());
        }
    }

    #[test]
    fn a_given_address_is_used_as_is() {
        for expose_all in [false, true] {
            let ports = r#"[{"IP":"192.168.1.5","PrivatePort":80,"PublicPort":8080,"Type":"tcp"},
                            {"IP":"fd00::5","PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]"#;
            assert_eq!(publish(ports, expose_all), ["tcp 192.168.1.5:8080 8080", "tcp [fd00::5]:8080 8080"]);
        }
    }

    #[test]
    fn ports_that_are_not_published_are_left_out() {
        // EXPOSE without -p
        assert!(publish(r#"[{"PrivatePort":80,"Type":"tcp"}]"#, true).is_empty());
        assert!(publish("[]", true).is_empty());
        assert!(publish("null", true).is_empty());
    }

    #[test]
    fn protocols_are_kept_apart() {
        let ports = r#"[{"IP":"0.0.0.0","PrivatePort":53,"PublicPort":53,"Type":"udp"},
                        {"IP":"0.0.0.0","PrivatePort":53,"PublicPort":53}]"#;
        assert_eq!(publish(ports, false), ["tcp 127.0.0.1:53 53", "udp 127.0.0.1:53 53"]);
    }

    #[test]
    fn ports_file() {
        let file = std::env::temp_dir().join(format!("lwm-ports-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        assert_eq!(Ports::read(&file).unwrap(), Ports::default());

        // these names can't change: a VM keeps the lwm that started it, so an older one may
        // have written the file
        let json = r#"{"published":[{"proto":"tcp","host":"127.0.0.1:80","port":80}],"failed":[{"proto":"udp","host":":53","port":53,"error":"in use"}]}"#;
        std::fs::write(&file, json).unwrap();
        let ports = Ports::read(&file).unwrap();
        assert_eq!(ports.published[0].host, "127.0.0.1:80");
        assert_eq!(ports.failed[0].error.as_deref(), Some("in use"));
        ports.write(&file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), json);
        std::fs::remove_file(&file).unwrap();
    }
}
