//! Publish container ports on the host: follow the engine's container events and
//! keep gvproxy's forwarder in step with the ports containers publish (`-p 8080:80`).

use crate::http;
use log::{info, warn};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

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

fn wanted(engine: &Path) -> anyhow::Result<BTreeSet<Fwd>> {
    let (code, body) = http::request(engine, "GET", "/containers/json", None, Duration::from_secs(10))?;
    if code != 200 {
        anyhow::bail!("listing containers: HTTP {code}");
    }
    let cs: Vec<Container> = serde_json::from_str(&body)?;
    let mut set = BTreeSet::new();
    for p in cs.into_iter().flat_map(|c| c.ports.unwrap_or_default()) {
        if p.public == 0 {
            continue;
        }
        // Like Docker: an unspecified address publishes on every host address.
        let local = match p.ip.as_str() {
            "" | "0.0.0.0" | "::" => format!(":{}", p.public),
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
    Ok(set)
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
    current: BTreeSet<Fwd>,
}

impl Forwarder {
    pub fn new(engine: PathBuf, gvapi: PathBuf, exec: PathBuf) -> Self {
        Forwarder { engine, gvapi, exec, current: BTreeSet::new() }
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
        let want = match wanted(&self.engine) {
            Ok(w) => w,
            Err(e) => return warn!("ports: {e:#}"),
        };
        log::debug!("ports: want {want:?}, have {:?}", self.current);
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
                    self.current.insert(f);
                }
                // e.g. the port is already in use on the host; retried on the next event
                Err(e) => warn!("ports: {} {}: {e:#}", f.proto, f.local),
            }
        }
    }

    /// Runs forever: reconcile on every container event, reconnecting when the engine restarts.
    ///
    /// The event stream is read on its own thread and never blocks: libkrun's vsock muxer
    /// stalls *every* guest connection while one host socket isn't being read, so doing the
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
