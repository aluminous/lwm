//! The VM process (`lwm __run NAME`): starts gvproxy, configures libkrun and
//! enters the VM. libkrun exits the process when the guest powers off.

use crate::config::{Config, FreePageReporting, Machine, SmallRelease};
use crate::forward::Forwarder;
use crate::guest;
use crate::image::Image;
use crate::process;
use anyhow::{anyhow, bail, Context, Result};
use log::{info, warn};
use krun::{
    BalloonDevice, BlockDevice, ConsoleDevice, DeviceManager, DiskFormat, FreePageReportingMode, FsDevice,
    MmioDeviceManager, NetDevice, NetFlags, Payload, PermissionSemantics, RngDevice, TermSize, TsiFlags, VmmBuilder,
    VsockDevice,
};
use std::os::fd::AsFd;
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
/// The guest's vsock context id.
const GUEST_CID: u64 = 3;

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

/// Whether this is one of the lines that libkrun logs, some as warnings, for each
/// connection to the guest that closes.
fn is_noise(target: &str, message: &str) -> bool {
    target.starts_with("krun_devices::virtio::vsock::")
        && (message.starts_with("immediately removing proxy: ") || message.starts_with("deferring proxy removal: "))
}

/// A logger that leaves out `is_noise`.
struct Quiet(env_logger::Logger);

impl log::Log for Quiet {
    fn enabled(&self, m: &log::Metadata) -> bool {
        self.0.enabled(m)
    }
    fn log(&self, r: &log::Record) {
        if self.0.matches(r) && !is_noise(r.target(), &r.args().to_string()) {
            self.0.log(r);
        }
    }
    fn flush(&self) {
        self.0.flush();
    }
}

/// Log to lwm.log; `level` is 0 (off) to 5 (trace). libkrun logs through the same logger.
/// From 4 (debug) on, its lines about closed connections are included.
fn init_log(m: &Machine, level: u32) -> Result<()> {
    let log = std::fs::OpenOptions::new().append(true).create(true).open(m.log_file())?;
    let level = match level {
        0 => log::LevelFilter::Off,
        1 => log::LevelFilter::Error,
        2 => log::LevelFilter::Warn,
        3 => log::LevelFilter::Info,
        4 => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    };
    let logger = env_logger::Builder::new()
        .filter_level(level)
        .format_timestamp_micros()
        .target(env_logger::Target::Pipe(Box::new(log)))
        .build();
    let logger: Box<dyn log::Log> =
        if level >= log::LevelFilter::Debug { Box::new(logger) } else { Box::new(Quiet(logger)) };
    log::set_boxed_logger(logger).context("starting the log")?;
    log::set_max_level(level);
    Ok(())
}

/// A host directory shared over virtio-fs. It has no DAX window: on macOS, libkrun 2.0.0
/// never connects these devices to the thread that maps files into the guest, so every
/// mapping would fail with ENOSYS, and the window would only cost the guest memory.
fn share(tag: &str, host: &Path, read_only: bool) -> Result<FsDevice<'static>> {
    let mut fs = if read_only { FsDevice::new_read_only(tag, host)? } else { FsDevice::new(tag, host)? };
    fs.set_permission_semantics(PermissionSemantics::LinuxSimplified)?;
    Ok(fs)
}

fn disk(id: &str, path: &Path, read_only: bool) -> Result<BlockDevice> {
    let mut d = BlockDevice::new(id, path, DiskFormat::Raw)?;
    d.set_read_only(read_only);
    Ok(d)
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

/// A gvproxy left behind by a crashed VM process. The number in its PID file may belong
/// to another program by now, so look for the file's path in the arguments.
fn leftover_gvproxy(pid_file: &Path) -> Option<i32> {
    process::from_pid_file(pid_file, |args| args.iter().any(|a| Path::new(a) == pid_file))
}

fn start_gvproxy(m: &Machine, cfg: &Config) -> Result<()> {
    let gv = find_gvproxy(cfg)?;
    let net = m.sock("gvproxy-net.sock");
    let api = m.sock("gvproxy-api.sock");
    if let Some(pid) = leftover_gvproxy(&m.sock("gvproxy.pid")) {
        unsafe { libc::kill(pid, libc::SIGTERM) };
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
/// host wakes from sleep (the guest's counter stops while the host sleeps). Also keep
/// its timezone right: `zone` is the one it booted with, `current` gives the one it
/// should have now, which changes when the user travels (None: leave it as is).
fn timesync(exec_sock: PathBuf, up: impl Fn() -> bool, mut zone: Option<String>, current: impl Fn() -> Option<String>) {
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

        let Some(tz) = current().filter(|tz| zone.as_ref() != Some(tz)) else { continue };
        match guest::exec_output(&exec_sock, &format!("/usr/lib/lwm/timezone {tz}")) {
            Ok((0, _)) => info!("timesync: set guest timezone to {tz}"),
            // 255: the connection closed before the command finished
            Ok((255, _)) => {
                warn!("timesync: timezone {tz}: connection closed");
                continue;
            }
            Ok((c, out)) => warn!("timesync: timezone {tz}: exit {c}: {}", out.trim()),
            Err(e) => {
                warn!("timesync: timezone {tz}: {e:#}");
                continue;
            }
        }
        zone = Some(tz); // even if the guest refused it: trying again won't help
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
    for s in ["exec.sock", "shell.sock", "docker.sock"] {
        let _ = std::fs::remove_file(m.sock(s));
    }
    let _ = std::fs::remove_file(m.ports_file());
    std::fs::create_dir_all(m.guest_config_dir())?;
    let zone = cfg.effective_timezone();
    std::fs::write(m.guest_config_dir().join("guest.env"), cfg.guest_env(&m.name, zone.as_deref()))?;
    // etc is made anew at each boot; the registry settings and the keychain's CAs add to it
    let etc = m.guest_config_dir().join("etc");
    if etc.exists() {
        std::fs::remove_dir_all(&etc)?;
    }
    cfg.registries.write(&cfg.engine, &etc).context("[registries] in config.toml")?;
    // logged once the logger is running
    let mac_certs = cfg.trust_mac_certs.then(|| crate::keychain::write(&etc));

    // Block the stop signals in every thread; one thread waits for them.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }

    if cfg.memory.small_release == SmallRelease::Reusable {
        std::env::set_var("KRUN_SMALL_RELEASE", "reusable");
    }
    start_gvproxy(m, &cfg)?;

    init_log(m, cfg.log_level)?;
    match mac_certs {
        Some(Ok(n)) if n > 0 => info!("trusting {n} CA certificates from the keychain in the VM"),
        Some(Err(e)) => warn!("can't read the keychain's trusted CAs; the VM starts without them: {e:#}"),
        _ => {}
    }

    let cmdline = format!("{} lwm.image={}", img.meta.cmdline, cfg.image_id);
    let payload = Payload::load_external(&img.kernel(), img.kernel_format()?, Some(&img.initrd()), &cmdline)?;

    // The guest console goes to a new file: wait_ready must not see "lwm: up" from the previous boot
    let _ = std::fs::remove_file(m.console_log());
    let console_log = std::fs::File::create(m.console_log())?;

    // The guest names disks (vda, vdb) by the order they're added in.
    let mut devices = MmioDeviceManager::new();
    let mut balloon = BalloonDevice::new()?;
    balloon.set_free_page_reporting_mode(match cfg.memory.free_page_reporting {
        FreePageReporting::Replace => FreePageReportingMode::Replace,
        FreePageReporting::Default => FreePageReportingMode::Default,
    });
    devices.add(balloon);
    devices.add(RngDevice::new()?);

    let mut console = ConsoleDevice::builder();
    console.add_inout_port("", None, Some(console_log.as_fd()), Some(&TermSize { cols: 0, rows: 0 }))?;
    devices.add(console.build()?);

    devices.add(share("lwm-config", &m.guest_config_dir(), true).context("config share")?);
    for (i, mnt) in cfg.mounts.iter().enumerate() {
        let host = Path::new(&mnt.host);
        if !host.is_dir() {
            warn!("mount {} does not exist; skipping", mnt.host);
            continue;
        }
        devices.add(share(&format!("m{i}"), host, mnt.read_only).with_context(|| format!("mount {}", mnt.host))?);
    }

    // vda: the shared read-only root; vdb: this machine's data disk
    devices.add(disk("root", &img.root(), true)?);
    devices.add(disk("data", &m.data_disk(), false)?);

    let mut vsock = VsockDevice::new(GUEST_CID, TsiFlags::empty())?;
    for (port, name) in [(PORT_EXEC, "exec.sock"), (PORT_SHELL, "shell.sock"), (PORT_ENGINE, "docker.sock")] {
        // listen = true: libkrun listens on the host socket and connects to the guest port
        vsock.add_unix_port(port, &m.sock(name), true);
    }
    devices.add(vsock);

    let mac: [u8; 6] = [0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xef];
    devices.add(NetDevice::new_unixgram_path("eth0", &m.sock("gvproxy-net.sock"), mac, NET_FEATURES, NetFlags::VFKIT)?);

    let mut vm = VmmBuilder::new();
    vm.vcpus(cfg.cpus)?.ram_mib(cfg.memory_mib)?.payload(payload).devices(devices);
    let vm = vm.build().context("creating the VM")?;

    let exec_sock = m.sock("exec.sock");
    std::thread::spawn({
        let s = exec_sock.clone();
        move || handle_signals(s)
    });
    if std::env::var_os("LWM_NO_TIMESYNC").is_none() {
        std::thread::spawn({
            let s = exec_sock.clone();
            let mm = Machine::new(&m.name).unwrap();
            let cfg = cfg.clone();
            move || timesync(s, move || mm.guest_up(), zone, move || cfg.effective_timezone())
        });
    }
    if std::env::var_os("LWM_NO_FORWARD").is_none() {
        std::thread::spawn({
            let f = Forwarder::new(m.docker_sock(), m.sock("gvproxy-api.sock"), m.sock("exec.sock"), m.ports_file(), cfg.expose_all);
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
    // only returns if the VM can't start
    match vm.run_and_exit() {
        Err(e) => Err(e).context("running the VM"),
        Ok(never) => never,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_closed_connections_are_noise() {
        let muxer = "krun_devices::virtio::vsock::muxer_thread";
        assert!(is_noise(muxer, "immediately removing proxy: ProxyKey { id: 1 }"));
        assert!(is_noise("krun_devices::virtio::vsock::muxer", "deferring proxy removal: ProxyKey { id: 1 }"));
        assert!(!is_noise(muxer, "dropping accepted connection 1: guest RX queue is full"));
        assert!(!is_noise("lwm::vm", "immediately removing proxy: 1"));
    }

    #[test]
    fn a_leftover_gvproxy_is_known_by_its_pid_file() {
        let dir = std::env::temp_dir().join(format!("lwm-gvproxy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("gvproxy.pid");
        assert_eq!(leftover_gvproxy(&file), None);

        // this test: running, but not gvproxy
        std::fs::write(&file, std::process::id().to_string()).unwrap();
        assert_eq!(leftover_gvproxy(&file), None);

        let mut gv = process::tests::spawn_with_args(&dir, &["gvproxy", "-pid-file", file.to_str().unwrap()]);
        std::fs::write(&file, gv.id().to_string()).unwrap();
        assert_eq!(leftover_gvproxy(&file), Some(gv.id() as i32));
        // another machine's gvproxy
        std::fs::write(dir.join("other.pid"), gv.id().to_string()).unwrap();
        assert_eq!(leftover_gvproxy(&dir.join("other.pid")), None);

        gv.kill().unwrap();
        gv.wait().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
