//! Hypervisor.framework only works in a binary signed with the
//! com.apple.security.hypervisor entitlement. An ad-hoc signature is enough,
//! so a binary built by `cargo install` can sign itself.

use anyhow::{bail, Context, Result};
use std::process::Command;

const ENTITLEMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.hypervisor</key>
    <true/>
</dict>
</plist>
"#;

pub fn is_entitled() -> Result<bool> {
    let exe = std::env::current_exe()?;
    let out = Command::new("codesign").args(["-d", "--entitlements", "-", "--xml"]).arg(&exe).output()?;
    Ok(String::from_utf8_lossy(&out.stdout).contains("com.apple.security.hypervisor"))
}

/// Signs the binary if needed. Returns true when it did (the caller should re-exec).
pub fn ensure_entitled() -> Result<bool> {
    if is_entitled()? {
        return Ok(false);
    }
    let exe = std::env::current_exe()?.canonicalize()?;
    eprintln!("lwm: adding the hypervisor entitlement to {} (ad-hoc codesign)", exe.display());
    let plist = std::env::temp_dir().join(format!("lwm-entitlements-{}.plist", std::process::id()));
    std::fs::write(&plist, ENTITLEMENTS)?;
    let st = Command::new("codesign")
        .args(["--force", "--sign", "-", "--entitlements"])
        .arg(&plist)
        .arg(&exe)
        .status()
        .context("running codesign")?;
    let _ = std::fs::remove_file(&plist);
    if !st.success() {
        bail!(
            "codesign failed; sign it yourself with:\n  codesign --force --sign - --entitlements <plist with com.apple.security.hypervisor> {}",
            exe.display()
        );
    }
    Ok(true)
}

/// Replace this process with a fresh copy of the (re-signed) binary.
pub fn reexec() -> ! {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().expect("current_exe");
    let err = Command::new(exe).args(std::env::args_os().skip(1)).exec();
    eprintln!("lwm: re-exec failed: {err}");
    std::process::exit(1)
}
