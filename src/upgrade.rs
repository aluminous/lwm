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
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::{home, list_machines, Config, Machine};
use crate::image::{self, Image};

const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
const RETRY_EVERY: Duration = Duration::from_secs(3600);

/// A downloaded image waiting for the next start: the reference it came from, and its id.
fn pending_file(m: &Machine) -> PathBuf {
    m.dir.join("next-image")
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

/// Remove a replaced image from the cache unless some machine still refers to it.
pub fn prune(id: &str) {
    for n in list_machines() {
        let Ok(m) = Machine::new(&n) else { return };
        match m.config() {
            Ok(c) if c.image_id != id => {}
            _ => return, // in use, or we can't tell
        }
        if std::fs::read_to_string(pending_file(&m)).map(|s| s.contains(id)).unwrap_or(false) {
            return;
        }
    }
    let _ = std::fs::remove_dir_all(home().join("images").join(id));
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
    fn pinned_references_stay() {
        assert!(tracks_updates("ghcr.io/o/i:latest"));
        assert!(!tracks_updates("ghcr.io/o/i@sha256:00"));
        assert!(!tracks_updates("dir:/tmp/out"));
    }
}
