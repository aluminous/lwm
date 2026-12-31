//! Keeping a machine's guest image current.
//!
//! A running machine checks its image reference once a day and downloads a newer
//! image in the background. The next `lwm start` switches to it, so starting never
//! waits for the network. `lwm upgrade` does both at once.
//!
//! Only the read-only root changes. Engine state lives on the data disk; the guest's
//! initramfs starts a fresh root overlay when `lwm.image=` on its command line changes.

use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::{home, Config, Machine};
use crate::image::{self, Image};

const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
const RETRY_EVERY: Duration = Duration::from_secs(3600);
const PENDING: &str = "next-image";

/// A downloaded image waiting for the next start: the reference it came from, and its id.
fn pending_file(m: &Machine) -> PathBuf {
    m.dir.join(PENDING)
}
/// Id of an image that didn't come up on this machine, so it isn't tried again.
fn bad_file(m: &Machine) -> PathBuf {
    m.dir.join("bad-image")
}
fn checked_file(m: &Machine) -> PathBuf {
    m.dir.join("image-checked")
}

/// Whether the reference can move: not a local build, and not pinned by digest.
fn tracks_updates(reference: &str) -> bool {
    !reference.starts_with("dir:") && !reference.contains('@')
}

pub fn version(id: &str) -> String {
    Image::open(id).map(|i| i.meta.version).unwrap_or_else(|_| id.chars().take(12).collect())
}

/// Point config.toml at another image. Only the id is edited, so comments stay, and a
/// config.toml that is a symlink (say, into a dotfiles repo) stays one.
pub fn set_image(m: &Machine, id: &str) -> Result<()> {
    edit_image_id(&m.config_path(), id)
}

fn edit_image_id(path: &Path, id: &str) -> Result<()> {
    let p = path.canonicalize().with_context(|| format!("reading {}", path.display()))?;
    let new = replace_image_id(&std::fs::read_to_string(&p)?, id).with_context(|| format!("editing {}", p.display()))?;
    let tmp = p.with_extension("toml.tmp");
    std::fs::write(&tmp, new)?;
    std::fs::set_permissions(&tmp, std::fs::metadata(&p)?.permissions())?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

fn replace_image_id(toml: &str, id: &str) -> Result<String> {
    let mut done = false;
    let mut in_table = false;
    let mut out = String::new();
    for line in toml.split_inclusive('\n') {
        in_table |= line.trim_start().starts_with('[');
        if !done && !in_table && line.split('=').next().map(str::trim) == Some("image_id") {
            // ids have no '#', so the first one starts a comment
            let comment = line.find('#').map(|i| format!("  {}", line[i..].trim_end())).unwrap_or_default();
            out += &format!("image_id = \"{id}\"{comment}\n");
            done = true;
        } else {
            out += line;
        }
    }
    if !done {
        bail!("no image_id setting found");
    }
    Ok(out)
}

/// The image downloaded for this machine, if `lwm start` should switch to it.
pub fn pending(m: &Machine, cfg: &Config) -> Option<String> {
    if !cfg.auto_upgrade {
        return None;
    }
    let s = std::fs::read_to_string(pending_file(m)).ok()?;
    let (reference, id) = s.trim().split_once('\n')?;
    // the user may have changed `image` since the download
    (reference == cfg.image && id != cfg.image_id && Image::open(id).is_ok()).then(|| id.to_string())
}

pub fn clear_pending(m: &Machine) {
    let _ = std::fs::remove_file(pending_file(m));
}

pub fn mark_bad(m: &Machine, id: &str) {
    let _ = std::fs::write(bad_file(m), id);
}

/// Fetch the newest image for the machine's reference; local builds are imported again.
pub fn fetch(cfg: &Config) -> Result<String> {
    match cfg.image.strip_prefix("dir:") {
        Some(d) => image::import_dir(Path::new(d)),
        None => image::pull(&cfg.image),
    }
}

/// Remove the cached images that no machine uses, now or at its next start.
pub fn prune() {
    let root = home();
    match image::remove_unused(&root, || named_images(&root.join("machines"))) {
        Ok(ids) => ids.iter().for_each(|id| info!("upgrade: removed image {id}, which no machine uses")),
        Err(e) => warn!("upgrade: can't clean up old images: {e:#}"),
    }
}

/// The ids of the images that the machines in `dir` name. Fails if it can't read one of
/// them (say, a config.toml with a typo, or on a disk that isn't there now), because an
/// image left out here is removed.
fn named_images(dir: &Path) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let d = e?.path();
        // follows a symlink, and fails if it leads nowhere
        if !std::fs::metadata(&d).with_context(|| format!("reading {}", d.display()))?.is_dir() {
            continue;
        }
        let config = d.join("config.toml");
        match config.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => {} // not a machine
            _ => ids.push(Config::load(&config)?.image_id),
        }
        let pending = d.join(PENDING);
        match std::fs::read_to_string(&pending) {
            Ok(s) => ids.extend(s.trim().split_once('\n').map(|(_, id)| id.to_string())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", pending.display())),
        }
    }
    Ok(ids)
}

/// Runs on its own thread in the VM process.
pub fn background(m: &Machine) {
    std::thread::sleep(Duration::from_secs(30));
    loop {
        // read again each time, so edits to config.toml count
        let due = std::fs::metadata(checked_file(m))
            .and_then(|f| f.modified())
            .map(|t| SystemTime::now().duration_since(t).map(|d| d > CHECK_EVERY).unwrap_or(true))
            .unwrap_or(true);
        if let (true, Ok(cfg)) = (due, m.config()) {
            if cfg.auto_upgrade && tracks_updates(&cfg.image) {
                match check(m, &cfg) {
                    Ok(()) => {
                        let _ = std::fs::write(checked_file(m), "");
                        prune();
                    }
                    Err(e) => warn!("upgrade: checking {}: {e:#}", cfg.image),
                }
            }
        }
        std::thread::sleep(RETRY_EVERY);
    }
}

fn check(m: &Machine, cfg: &Config) -> Result<()> {
    let id = image::resolve(&cfg.image)?;
    if id == cfg.image_id {
        clear_pending(m);
        return Ok(());
    }
    if std::fs::read_to_string(bad_file(m)).map(|b| b.trim() == id).unwrap_or(false) {
        return Ok(());
    }
    info!("upgrade: downloading a newer {}", cfg.image);
    let _hold = image::hold(&home())?;
    let id = image::pull(&cfg.image)?;
    std::fs::write(pending_file(m), format!("{}\n{id}\n", cfg.image))?;
    info!("upgrade: image {} is ready; the next start uses it", version(&id));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_id_edit_keeps_the_rest() {
        let t = "# mine\ncpus = 4\nimage = \"a:latest\"\nimage_id = \"old\"\n\n[x]\nimage_id = \"keep\"\n";
        let n = replace_image_id(t, "new").unwrap();
        assert_eq!(n, t.replace("\"old\"", "\"new\""));
        assert!(replace_image_id("[x]\nimage_id = \"keep\"\n", "new").is_err());
    }

    #[test]
    fn image_id_edit_keeps_its_comment() {
        let n = replace_image_id("image_id = \"old\"  # note\ncpus = 4\n", "new").unwrap();
        assert_eq!(n, "image_id = \"new\"  # note\ncpus = 4\n");
    }

    #[test]
    fn image_id_edit_follows_symlinks_and_keeps_the_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let d = std::env::temp_dir().join(format!("lwm-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (real, link) = (d.join("real.toml"), d.join("config.toml"));
        std::fs::write(&real, "image_id = \"old\"\ncpus = 4\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&real, &link).unwrap();
        edit_image_id(&link, "new").unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "image_id = \"new\"\ncpus = 4\n");
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn named_images_are_those_of_every_machine() {
        let d = std::env::temp_dir().join(format!("lwm-named-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert!(named_images(&d).is_err());
        let machine = |name: &str, id: &str| {
            std::fs::create_dir_all(d.join(name)).unwrap();
            let config = d.join(name).join("config.toml");
            Config::new(2, 2048, 20, "docker", "a:latest", id).save(&config).unwrap();
            config
        };
        let names = || {
            let mut v = named_images(&d)?;
            v.sort();
            anyhow::Ok(v.join(" "))
        };
        machine("one", "a");
        machine("two", "b");
        std::fs::write(d.join("two").join(PENDING), "a:latest\nc\n").unwrap();
        // neither is a machine
        std::fs::create_dir(d.join("empty")).unwrap();
        std::fs::write(d.join(".DS_Store"), "").unwrap();
        assert_eq!(names().unwrap(), "a b c");

        // a machine it can't read
        let config = machine("three", "d");
        assert_eq!(names().unwrap(), "a b c d");
        std::fs::write(&config, "cpus = ").unwrap();
        assert!(names().is_err());
        std::fs::remove_file(&config).unwrap();
        std::os::unix::fs::symlink(d.join("gone.toml"), &config).unwrap();
        assert!(names().is_err());
        std::fs::remove_dir_all(d.join("three")).unwrap();
        std::os::unix::fs::symlink(d.join("gone"), d.join("three")).unwrap();
        assert!(names().is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn pinned_references_stay() {
        assert!(tracks_updates("ghcr.io/o/i:latest"));
        assert!(!tracks_updates("ghcr.io/o/i@sha256:00"));
        assert!(!tracks_updates("dir:/tmp/out"));
    }
}
