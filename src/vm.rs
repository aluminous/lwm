//! The VM process (`lwm __run NAME`): starts gvproxy, configures libkrun and
//! enters the VM. libkrun exits the process when the guest powers off.

use crate::config::{Config, Machine};
use crate::forward::Forwarder;
use crate::guest;
use crate::image::Image;
use anyhow::{anyhow, bail, Context, Result};
use log::{info, warn};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NET_FEATURE_CSUM: u32 = 1 << 0;
const NET_FEATURE_GUEST_CSUM: u32 = 1 << 1;
const NET_FEATURE_GUEST_TSO4: u32 = 1 << 7;
const NET_FEATURE_GUEST_UFO: u32 = 1 << 10;
const NET_FEATURE_HOST_TSO4: u32 = 1 << 11;
const NET_FEATURE_HOST_UFO: u32 = 1 << 14;
const NET_FEATURES: u32 = NET_FEATURE_CSUM
    | NET_FEATURE_GUEST_CSUM
    | NET_FEATURE_GUEST_TSO4
    | NET_FEATURE_GUEST_UFO
    | NET_FEATURE_HOST_TSO4
    | NET_FEATURE_HOST_UFO;
const NET_FLAG_VFKIT: u32 = 1 << 0;
const FS_SEMANTICS_SIMPLIFIED: u32 = 1;
const DISK_FORMAT_RAW: u32 = 0;
const KRUN_LOG_OPTION_NO_ENV: u32 = 1;

pub const PORT_EXEC: u32 = 1024;
pub const PORT_SHELL: u32 = 1025;
pub const PORT_ENGINE: u32 = 2375;

/// gvproxy must not outlive the VM, and libkrun leaves the process without running
/// atexit handlers. A forked watchdog holds the read end of a pipe whose write end only
/// this process has; when this process is gone (however it ended), the read returns
/// and the watchdog stops gvproxy. Call before any threads are started.
fn watch_gvproxy(gvproxy: i32) -> Result<()> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        bail!("pipe: {}", std::io::Error::last_os_error());
    }
    match unsafe { libc::fork() } {
        -1 => bail!("fork: {}", std::io::Error::last_os_error()),
        0 => unsafe {
            // child: only async-signal-safe calls from here on
            libc::close(fds[1]);
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
            let mut b = 0u8;
            while libc::read(fds[0], &mut b as *mut u8 as *mut libc::c_void, 1) < 0 {}
            libc::kill(gvproxy, libc::SIGTERM);
            libc::_exit(0);
        },
        _ => {
            unsafe { libc::close(fds[0]) };
            Ok(()) // the write end stays open until this process exits
        }
    }
}

fn cstr(p: &Path) -> Result<CString> {
    Ok(CString::new(p.as_os_str().as_bytes())?)
}

fn check(ret: i32, what: &str) -> Result<()> {
    if ret < 0 {
        bail!("libkrun: {what} failed ({})", std::io::Error::from_raw_os_error(-ret));
    }
    Ok(())
}

pub fn find_gvproxy(cfg: &Config) -> Result<PathBuf> {
    if let Some(p) = &cfg.gvproxy {
        return Ok(PathBuf::from(p));
    }
    let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join("gvproxy")).collect())
        .unwrap_or_default();
    for p in [
        "/opt/homebrew/opt/podman/libexec/podman/gvproxy",
        "/opt/homebrew/libexec/podman/gvproxy",
        "/usr/local/opt/podman/libexec/podman/gvproxy",
        "/opt/podman/bin/gvproxy",
        "/usr/local/libexec/podman/gvproxy",
    ] {
        candidates.push(PathBuf::from(p));
    }
    candidates.into_iter().find(|p| p.is_file()).ok_or_else(|| {
        anyhow!("gvproxy not found; install podman (`brew install podman`) or set gvproxy = \"/path/to/gvproxy\" in config.toml")
    })
}

fn wait_for(p: &Path, timeout: Duration) -> bool {
    let t = Instant::now();
    while !p.exists() {
        if t.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn start_gvproxy(m: &Machine, cfg: &Config) -> Result<()> {
    let gv = find_gvproxy(cfg)?;
    let net = m.sock("gvproxy-net.sock");
    let api = m.sock("gvproxy-api.sock");
    // a gvproxy left behind by a crashed VM process
    if let Ok(pid) = std::fs::read_to_string(m.sock("gvproxy.pid")) {
        if let Ok(pid) = pid.trim().parse::<i32>() {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    let _ = std::fs::remove_file(&net);
    let _ = std::fs::remove_file(&api);
    let child = Command::new(&gv)
        .arg("-mtu")
        .arg("1500")
        .arg("-ssh-port")
        .arg("-1")
        .arg("-listen-vfkit")
        .arg(format!("unixgram://{}", net.display()))
        .arg("-listen")
        .arg(format!("unix://{}", api.display()))
        .arg("-pid-file")
        .arg(m.sock("gvproxy.pid"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(m.dir.join("gvproxy.log"))?)
        .spawn()
        .with_context(|| format!("starting {}", gv.display()))?;
    watch_gvproxy(child.id() as i32)?;
    if !wait_for(&net, Duration::from_secs(10)) || !wait_for(&api, Duration::from_secs(10)) {
        bail!("gvproxy did not start; see {}", m.dir.join("gvproxy.log").display());
    }
    Ok(())
}

/// Keep the guest clock right: set it once the guest is up, and again whenever the
/// host wakes from sleep (the guest's counter stops while the host sleeps).
fn timesync(exec_sock: PathBuf, up: impl Fn() -> bool) {
    let set = |why: &str| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let cmd = format!("date -u -s @{}.{:09} >/dev/null", now.as_secs(), now.subsec_nanos());
        match guest::exec_output(&exec_sock, &cmd) {
            Ok((0, _)) => info!("timesync: set guest clock ({why})"),
            Ok((c, out)) => warn!("timesync: exit {c}: {}", out.trim()),
            Err(e) => warn!("timesync: {e:#}"),
        }
    };
    let mut synced = false;
    let (mut wall, mut mono) = (SystemTime::now(), Instant::now());
    loop {
        std::thread::sleep(Duration::from_secs(5));
        if !synced {
            if up() && guest::exec_output(&exec_sock, "true").ok().map(|r| r.0) == Some(0) {
                set("boot");
                synced = true;
            }
            continue;
        }
        let (w, m) = (SystemTime::now(), Instant::now());
        let dw = w.duration_since(wall).unwrap_or_default();
        let dm = m.duration_since(mono);
        if dw > dm + Duration::from_secs(2) {
            set("host woke");
        }
        (wall, mono) = (w, m);
    }
}

/// Graceful shutdown on SIGTERM/SIGINT: ask the guest to power off, force it after 30 s.
fn handle_signals(exec_sock: PathBuf) {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        let mut sig = 0;
        libc::sigwait(&set, &mut sig);
    }
    info!("stopping: asking the guest to power off");
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(30));
        warn!("guest did not power off in 30 s; exiting");
        std::process::exit(1);
    });
    let _ = guest::exec_output(&exec_sock, "/usr/lib/lwm/poweroff");
}

pub fn run(m: &Machine) -> Result<()> {
    let cfg = m.config()?;
    let img = Image::open(&cfg.image_id)?;
    m.check_socket_paths()?;
    std::fs::create_dir_all(m.run_dir())?;
    for s in ["exec.sock", "shell.sock", "docker.sock", "ports.json"] {
        let _ = std::fs::remove_file(m.sock(s));
    }
    std::fs::create_dir_all(m.guest_config_dir())?;
    std::fs::write(m.guest_config_dir().join("guest.env"), cfg.guest_env(&m.name))?;
    cfg.registries.write(&cfg.engine, &m.guest_config_dir().join("etc")).context("[registries] in config.toml")?;

    // Block the stop signals in every thread; one thread waits for them.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }

    if cfg.memory.small_release == "reusable" {
        std::env::set_var("KRUN_SMALL_RELEASE", "reusable");
    }
    start_gvproxy(m, &cfg)?;

    let log = std::fs::OpenOptions::new().append(true).create(true).open(m.log_file())?;
    use std::os::fd::AsRawFd;
    check(unsafe { krun::krun_init_log(log.as_raw_fd(), cfg.log_level, 0, KRUN_LOG_OPTION_NO_ENV) }, "init_log")?;
    std::mem::forget(log);

    let ctx = krun::krun_create_ctx();
    check(ctx, "create_ctx")?;
    let ctx = ctx as u32;
    check(krun::krun_set_vm_config(ctx, cfg.cpus, cfg.memory_mib), "set_vm_config")?;

    let cmdline = CString::new(format!("{} lwm.image={}", img.meta.cmdline, cfg.image_id))?;
    let (kernel, initrd) = (cstr(&img.kernel())?, cstr(&img.initrd())?);
    check(
        unsafe { krun::krun_set_kernel(ctx, kernel.as_ptr(), img.kernel_format()?, initrd.as_ptr(), cmdline.as_ptr()) },
        "set_kernel",
    )?;

    // vda: the shared read-only root; vdb: this machine's data disk
    let (root, data) = (cstr(&img.root())?, cstr(&m.data_disk())?);
    check(unsafe { krun::krun_add_disk2(ctx, c"root".as_ptr(), root.as_ptr(), DISK_FORMAT_RAW, true) }, "add root disk")?;
    check(unsafe { krun::krun_add_disk2(ctx, c"data".as_ptr(), data.as_ptr(), DISK_FORMAT_RAW, false) }, "add data disk")?;

    let net = cstr(&m.sock("gvproxy-net.sock"))?;
    let mac: [u8; 6] = [0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xef];
    check(
        unsafe { krun::krun_add_net_unixgram(ctx, net.as_ptr(), -1, mac.as_ptr(), NET_FEATURES, NET_FLAG_VFKIT) },
        "add net",
    )?;

    let gcfg = cstr(&m.guest_config_dir())?;
    check(
        unsafe { krun::krun_add_virtiofs4(ctx, c"lwm-config".as_ptr(), gcfg.as_ptr(), 0, true, FS_SEMANTICS_SIMPLIFIED) },
        "add config share",
    )?;
    for (i, mnt) in cfg.mounts.iter().enumerate() {
        if !Path::new(&mnt.host).is_dir() {
            warn!("mount {} does not exist; skipping", mnt.host);
            continue;
        }
        let tag = CString::new(format!("m{i}"))?;
        let path = CString::new(mnt.host.as_bytes())?;
        check(
            unsafe {
                krun::krun_add_virtiofs4(ctx, tag.as_ptr(), path.as_ptr(), cfg.dax_mib << 20, mnt.read_only, FS_SEMANTICS_SIMPLIFIED)
            },
            "add mount",
        )?;
    }

    for (port, name) in [(PORT_EXEC, "exec.sock"), (PORT_SHELL, "shell.sock"), (PORT_ENGINE, "docker.sock")] {
        let p = cstr(&m.sock(name))?;
        // listen = true: libkrun listens on the host socket and connects to the guest port
        check(unsafe { krun::krun_add_vsock_port2(ctx, port, p.as_ptr(), true) }, "add vsock port")?;
    }
    let console = cstr(&m.console_log())?;
    let _ = std::fs::remove_file(m.console_log());
    check(unsafe { krun::krun_set_console_output(ctx, console.as_ptr()) }, "set console")?;
    let fpr = if cfg.memory.free_page_reporting == "replace" { 1 } else { 0 };
    check(krun::krun_set_balloon_free_page_reporting_mode(ctx, fpr), "set free page reporting")?;

    let exec_sock = m.sock("exec.sock");
    std::thread::spawn({
        let s = exec_sock.clone();
        move || handle_signals(s)
    });
    if std::env::var_os("LWM_NO_TIMESYNC").is_none() {
        std::thread::spawn({
            let s = exec_sock.clone();
            let mm = Machine::new(&m.name).unwrap();
            move || timesync(s, move || mm.guest_up())
        });
    }
    if std::env::var_os("LWM_NO_FORWARD").is_none() {
        std::thread::spawn({
            let f = Forwarder::new(m.docker_sock(), m.sock("gvproxy-api.sock"), m.sock("exec.sock"), m.sock("ports.json"), cfg.expose_all);
            let mm = Machine::new(&m.name).unwrap();
            move || {
                while !mm.guest_up() {
                    std::thread::sleep(Duration::from_millis(200));
                }
                f.run()
            }
        });
    }
    std::thread::spawn({
        let mm = Machine::new(&m.name).unwrap();
        move || crate::upgrade::background(&mm)
    });

    std::fs::write(m.pid_file(), std::process::id().to_string())?;
    info!("starting VM: {} vCPUs, {} MiB, image {}", cfg.cpus, cfg.memory_mib, img.meta.version);
    check(krun::krun_start_enter(ctx), "start_enter")?;
    Ok(())
}
