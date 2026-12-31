//! Guest images: an OCI artifact (kernel.gz, initrd.img, root.erofs, lwm.json)
//! pulled from a registry, or imported from a local build directory.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::home;

pub const FILES: [&str; 4] = ["kernel.gz", "initrd.img", "root.erofs", "lwm.json"];

#[derive(Deserialize, Clone, Debug)]
pub struct ImageMeta {
    pub version: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub kernel: String,
    pub kernel_format: String,
    pub cmdline: String,
}

pub struct Image {
    pub dir: PathBuf,
    pub meta: ImageMeta,
}

impl Image {
    pub fn open(id: &str) -> Result<Self> {
        let dir = home().join("images").join(id);
        if !dir.join(".complete").exists() {
            bail!("image {id} is not in the cache ({}); run `lwm init` again", dir.display());
        }
        let meta: ImageMeta = serde_json::from_slice(&std::fs::read(dir.join("lwm.json"))?)
            .context("reading lwm.json")?;
        Ok(Image { dir, meta })
    }
    pub fn kernel(&self) -> PathBuf {
        self.dir.join("kernel.gz")
    }
    pub fn initrd(&self) -> PathBuf {
        self.dir.join("initrd.img")
    }
    pub fn root(&self) -> PathBuf {
        self.dir.join("root.erofs")
    }
    pub fn kernel_format(&self) -> Result<krun::KernelFormat> {
        Ok(match self.meta.kernel_format.as_str() {
            "raw" => krun::KernelFormat::Raw,
            // libkrun's arm64 "PE+gzip" loader decompresses from the first gzip header,
            // so a gzipped Image works as-is
            "image-gz" | "pe-gz" => krun::KernelFormat::PeGz,
            f => bail!("unsupported kernel format {f:?}"),
        })
    }
}

/// Lock `file` in the image cache. The lock goes away with the file handle. None if `op`
/// includes LOCK_NB and another handle has the lock.
fn lock(root: &Path, file: &str, op: i32) -> Result<Option<File>> {
    let images = root.join("images");
    std::fs::create_dir_all(&images)?;
    let f = File::create(images.join(file))?;
    while unsafe { libc::flock(f.as_raw_fd(), op) } != 0 {
        let e = std::io::Error::last_os_error();
        match e.kind() {
            ErrorKind::Interrupted => {}
            ErrorKind::WouldBlock => return Ok(None),
            _ => bail!("locking the image cache: {e}"),
        }
    }
    Ok(Some(f))
}

/// Keeps every image in the cache while it exists.
pub struct Hold {
    _lock: Option<File>,
}

/// Take this before getting an image that no machine names yet, or before switching a
/// machine to another one, and keep it until the machine's files name the right image.
/// Any number of processes can have one.
pub fn hold(root: &Path) -> Result<Hold> {
    Ok(Hold { _lock: lock(root, ".hold", libc::LOCK_SH)? })
}

/// Remove the cached images that `in_use` doesn't return, also those that were downloaded
/// only in part. Returns the ids of the removed ones. Does nothing while another process
/// downloads an image or has a `Hold`; the next call gets them.
pub fn remove_unused(root: &Path, in_use: impl Fn() -> Result<Vec<String>>) -> Result<Vec<String>> {
    let Some(_hold) = lock(root, ".hold", libc::LOCK_EX | libc::LOCK_NB)? else { return Ok(vec![]) };
    // the download lock too: an lwm from before `Hold` takes only that
    let Some(_pull) = lock(root, ".lock", libc::LOCK_EX | libc::LOCK_NB)? else { return Ok(vec![]) };
    let in_use = in_use()?; // only now, when no process is about to change it
    let mut removed = Vec::new();
    for e in std::fs::read_dir(root.join("images"))? {
        let e = e?;
        let Ok(id) = e.file_name().into_string() else { continue };
        if !e.file_type()?.is_dir() || !is_id(&id) || in_use.contains(&id) {
            continue;
        }
        // first, so that an image that is removed only in part doesn't count as complete
        match std::fs::remove_file(e.path().join(".complete")) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        std::fs::remove_dir_all(e.path())?;
        removed.push(id);
    }
    Ok(removed)
}

/// Whether `s` is an image id: a manifest digest, or `local-` and part of one.
fn is_id(s: &str) -> bool {
    let (hex, len) = s.strip_prefix("local-").map_or((s, 64), |h| (h, 16));
    hex.len() == len && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Copy a local build (the output directory of image/build.sh) into the cache.
pub fn import_dir(src: &Path) -> Result<String> {
    let mut h = Sha256::new();
    for f in FILES {
        let p = src.join(f);
        let mut file = File::open(&p).with_context(|| format!("opening {}", p.display()))?;
        h.update(f.as_bytes());
        h.update(hash_reader(&mut file)?.as_bytes());
    }
    let id = format!("local-{}", &hex(&h.finalize())[..16]);
    let dir = home().join("images").join(&id);
    if !dir.join(".complete").exists() {
        std::fs::create_dir_all(&dir)?;
        for f in FILES {
            // std::fs::copy clones the file on APFS, so this costs no disk space
            std::fs::copy(src.join(f), dir.join(f))?;
        }
        std::fs::write(dir.join(".complete"), src.display().to_string())?;
    }
    Ok(id)
}

struct Ref {
    registry: String,
    repo: String,
    reference: String,
}

fn parse_ref(s: &str) -> Result<Ref> {
    let (registry, rest) = s.split_once('/').ok_or_else(|| anyhow!("image reference must include a registry: {s}"))?;
    let (repo, reference) = if let Some((r, d)) = rest.split_once('@') {
        (r.to_string(), d.to_string())
    } else if let Some(i) = rest.rfind(':') {
        (rest[..i].to_string(), rest[i + 1..].to_string())
    } else {
        (rest.to_string(), "latest".to_string())
    };
    Ok(Ref { registry: registry.into(), repo, reference })
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .redirects(0).user_agent(concat!("lwm/", env!("CARGO_PKG_VERSION"))).build()
}

/// Anonymous bearer token for pulling, following the registry's WWW-Authenticate challenge.
fn token(a: &ureq::Agent, r: &Ref) -> Result<Option<String>> {
    let challenge = match a.get(&format!("https://{}/v2/", r.registry)).call() {
        Ok(_) => return Ok(None),
        Err(ureq::Error::Status(401, resp)) => resp.header("www-authenticate").unwrap_or("").to_string(),
        Err(e) => return Err(e.into()),
    };
    let params = challenge.strip_prefix("Bearer ").ok_or_else(|| anyhow!("unsupported auth: {challenge}"))?;
    let mut realm = String::new();
    let mut service = String::new();
    for kv in params.split(',') {
        if let Some((k, v)) = kv.trim().split_once('=') {
            let v = v.trim_matches('"').to_string();
            match k {
                "realm" => realm = v,
                "service" => service = v,
                _ => {}
            }
        }
    }
    #[derive(Deserialize)]
    struct Tok {
        token: Option<String>,
        access_token: Option<String>,
    }
    let t = a
        .get(&realm)
        .query("service", &service)
        .query("scope", &format!("repository:{}:pull", r.repo))
        .call()?
        .into_reader();
    let t: Tok = serde_json::from_reader(t)?;
    Ok(t.token.or(t.access_token))
}

fn get(a: &ureq::Agent, url: &str, tok: &Option<String>, accept: &str) -> Result<ureq::Response> {
    let mut req = a.get(url).set("Accept", accept);
    if let Some(t) = tok {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) if !(300..400).contains(&code) => {
            bail!("GET {url}: HTTP {code} {}", r.into_string().unwrap_or_default().chars().take(200).collect::<String>())
        }
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(e.into()),
    };
    if (300..400).contains(&resp.status()) {
        // blob storage redirects to a signed URL, which must not get our token
        let loc = resp.header("location").ok_or_else(|| anyhow!("redirect without location"))?.to_string();
        return Ok(a.get(&loc).call()?);
    }
    Ok(resp)
}

/// The id `reference` points at now, without downloading the image.
pub fn resolve(reference: &str) -> Result<String> {
    let r = parse_ref(reference)?;
    let a = agent();
    let tok = token(&a, &r)?;
    Ok(manifest(&a, &r, &tok, reference)?.0)
}

/// Fetch the manifest; returns its digest (hex) and body.
fn manifest(a: &ureq::Agent, r: &Ref, tok: &Option<String>, reference: &str) -> Result<(String, Vec<u8>)> {
    let accept = "application/vnd.oci.image.manifest.v1+json";
    let url = format!("https://{}/v2/{}/manifests/{}", r.registry, r.repo, r.reference);
    let mut body = Vec::new();
    get(a, &url, tok, accept)?.into_reader().read_to_end(&mut body)?;
    let id = hex(&Sha256::digest(&body));
    if r.reference.starts_with("sha256:") && r.reference != format!("sha256:{id}") {
        bail!("manifest digest mismatch for {reference}");
    }
    Ok((id, body))
}

/// Pull an image into the cache and return its id (the manifest digest, hex).
pub fn pull(reference: &str) -> Result<String> {
    let r = parse_ref(reference)?;
    let a = agent();
    let tok = token(&a, &r)?;
    let (id, body) = manifest(&a, &r, &tok, reference)?;
    // One download at a time: several machines may want the same image.
    let _lock = lock(&home(), ".lock", libc::LOCK_EX)?;
    let dir = home().join("images").join(&id);
    if dir.join(".complete").exists() {
        return Ok(id);
    }

    #[derive(Deserialize)]
    struct Layer {
        digest: String,
        size: u64,
        #[serde(default)]
        annotations: std::collections::HashMap<String, String>,
    }
    #[derive(Deserialize)]
    struct Manifest {
        layers: Vec<Layer>,
    }
    let m: Manifest = serde_json::from_slice(&body).context("parsing manifest")?;
    std::fs::create_dir_all(&dir)?;
    for f in FILES {
        let layer = m
            .layers
            .iter()
            .find(|l| l.annotations.get("org.opencontainers.image.title").map(String::as_str) == Some(f))
            .ok_or_else(|| anyhow!("{reference} has no {f}; is it an lwm image?"))?;
        if dir.join(f).exists() {
            continue; // verified and complete from an interrupted pull
        }
        eprintln!("pulling {f} ({} MB)", layer.size >> 20);
        let url = format!("https://{}/v2/{}/blobs/{}", r.registry, r.repo, layer.digest);
        let mut rd = get(&a, &url, &tok, "*/*")?.into_reader();
        let tmp = dir.join(format!("{f}.part"));
        let mut out = File::create(&tmp)?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = rd.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        if format!("sha256:{}", hex(&h.finalize())) != layer.digest {
            bail!("digest mismatch for {f}");
        }
        std::fs::rename(&tmp, dir.join(f))?;
    }
    std::fs::write(dir.join(".complete"), reference)?;
    Ok(id)
}

fn hash_reader(r: &mut impl Read) -> Result<String> {
    let mut h = Sha256::new();
    std::io::copy(r, &mut h)?;
    Ok(hex(&h.finalize()))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const USED: &str = "local-0000000000000001";
    const OLD: &str = "local-0000000000000002";

    /// An empty directory with two cached images, USED and OLD.
    fn cache(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("lwm-image-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for id in [USED, OLD] {
            let dir = root.join("images").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            for f in FILES.iter().chain(&[".complete"]) {
                std::fs::write(dir.join(f), "x").unwrap();
            }
        }
        root
    }

    fn remove(root: &Path) -> Vec<String> {
        remove_unused(root, || Ok(vec![USED.to_string()])).unwrap()
    }

    #[test]
    fn removes_only_unused_images() {
        let root = cache("unused");
        let images = root.join("images");
        // a download that was cut off
        let part = "ab".repeat(32);
        std::fs::create_dir(images.join(&part)).unwrap();
        std::fs::write(images.join(&part).join("root.erofs.part"), "x").unwrap();
        // not lwm's
        std::fs::create_dir(images.join("mine")).unwrap();
        std::os::unix::fs::symlink(images.join(USED), images.join("local-0000000000000003")).unwrap();

        let mut removed = remove(&root);
        removed.sort();
        assert_eq!(removed, [part.as_str(), OLD]);
        let mut left: Vec<_> =
            std::fs::read_dir(&images).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, [".hold", ".lock", USED, "local-0000000000000003", "mine"]);
        assert!(FILES.iter().all(|f| images.join(USED).join(f).exists()));
        assert!(remove(&root).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn removes_nothing_while_images_are_held_or_downloaded() {
        let root = cache("held");
        let (a, b) = (hold(&root).unwrap(), hold(&root).unwrap());
        assert!(remove(&root).is_empty());
        drop(a);
        assert!(remove(&root).is_empty());
        drop(b);
        let pull = lock(&root, ".lock", libc::LOCK_EX).unwrap();
        assert!(remove(&root).is_empty());
        drop(pull);
        assert_eq!(remove(&root), [OLD]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn removes_nothing_when_the_used_images_are_unknown() {
        let root = cache("unknown");
        assert!(remove_unused(&root, || bail!("can't tell")).is_err());
        assert!(root.join("images").join(OLD).join(".complete").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn ids() {
        assert!(is_id(&hex(&Sha256::digest(b"x"))));
        assert!(is_id(USED));
        for s in ["", "local-", "mine", "local-000000000000000g", &"a".repeat(63), &format!("local-{}", "a".repeat(64))] {
            assert!(!is_id(s), "{s}");
        }
    }
}
