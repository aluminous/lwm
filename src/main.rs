mod config;
mod df;
mod forward;
mod guest;
mod http;
mod image;
mod keychain;
mod process;
mod registries;
mod sign;
mod status;
mod upgrade;
mod vm;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use config::{Config, Machine};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Default image; CI publishes it from image/ (see .github/workflows/image.yml).
pub const DEFAULT_IMAGE: &str = match option_env!("LWM_DEFAULT_IMAGE") {
    Some(i) => i,
    None => "ghcr.io/aluminous/lwm-image:latest",
};

#[derive(Parser)]
#[command(name = "lwm", version, about = "A lightweight Docker/Podman machine for macOS, on libkrun")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a machine (pulls the image if needed)
    Init {
        #[arg(default_value = "default")]
        name: String,
        #[arg(long, default_value_t = 4)]
        cpus: u8,
        /// Memory in MiB. Guest RAM that isn't in use is given back to macOS.
        #[arg(long, default_value_t = 8192)]
        memory: u32,
        /// Data disk size in GiB (sparse: only used blocks take space)
        #[arg(long, default_value_t = 100)]
        disk: u64,
        /// Container engine in the guest: docker or podman
        #[arg(long, default_value = "docker")]
        engine: String,
        /// Image reference to pull
        #[arg(long, default_value = DEFAULT_IMAGE)]
        image: String,
        /// Use a local image build (the output directory of image/build.sh) instead of pulling
        #[arg(long, conflicts_with = "image")]
        image_dir: Option<PathBuf>,
        /// Start the machine after creating it
        #[arg(long)]
        now: bool,
    },
    /// Start a machine
    Start {
        #[arg(default_value = "default")]
        name: String,
        /// Run in the foreground (logs to the terminal; Ctrl-C stops the machine)
        #[arg(long)]
        foreground: bool,
    },
    /// Switch a machine to the newest image now (restarts it if it's running)
    Upgrade {
        #[arg(default_value = "default")]
        name: String,
    },
    /// Stop a machine
    Stop {
        #[arg(default_value = "default")]
        name: String,
    },
    /// Show a machine's state, resource use and image; fails unless its engine answers
    Status {
        #[arg(default_value = "default")]
        name: String,
    },
    /// Show what takes up a machine's disk: images, containers, volumes, build cache
    Df {
        #[arg(default_value = "default")]
        name: String,
    },
    /// List machines
    #[command(alias = "ls")]
    List,
    /// Open a shell in a machine, or run a command: lwm shell [NAME] [-- CMD...]
    Shell {
        #[arg(default_value = "default")]
        name: String,
        /// Send stdin to the command (read until EOF), like `docker exec -i`
        #[arg(short, long)]
        interactive: bool,
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Show published ports, and any that couldn't be published on the host
    Ports {
        #[arg(default_value = "default")]
        name: String,
    },
    /// Print the environment for the docker CLI: eval "$(lwm env)"
    Env {
        #[arg(default_value = "default")]
        name: String,
    },
    /// Show the guest console and lwm logs
    Logs {
        #[arg(default_value = "default")]
        name: String,
    },
    /// Delete a machine and its data disk
    Rm {
        #[arg(default_value = "default")]
        name: String,
        #[arg(short, long)]
        force: bool,
    },
    /// Sign this binary with the hypervisor entitlement (done automatically on start)
    Setup,
    #[command(hide = true, name = "__run")]
    Run { name: String },
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = real_main(cli) {
        eprintln!("lwm: {e:#}");
        std::process::exit(1);
    }
}

fn real_main(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Init { name, cpus, memory, disk, engine, image, image_dir, now } => {
            init(&name, cpus, memory, disk, &engine, &image, image_dir)?;
            if now {
                start(&name, false)?;
            }
            Ok(())
        }
        Cmd::Start { name, foreground } => start(&name, foreground),
        Cmd::Upgrade { name } => upgrade(&name),
        Cmd::Stop { name } => stop(&Machine::new(&name)?),
        Cmd::Status { name } => {
            if !status::show(&Machine::new(&name)?)? {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Df { name } => df::show(&Machine::new(&name)?),
        Cmd::List => list(),
        Cmd::Shell { name, interactive, cmd } => shell(&name, interactive, cmd),
        Cmd::Ports { name } => ports(&name),
        Cmd::Env { name } => {
            let m = Machine::new(&name)?;
            m.config()?;
            println!("export DOCKER_HOST=unix://{}", m.docker_sock().display());
            Ok(())
        }
        Cmd::Logs { name } => {
            let m = Machine::new(&name)?;
            for f in [m.log_file(), m.console_log()] {
                println!("==> {} <==", f.display());
                print!("{}", std::fs::read_to_string(&f).unwrap_or_default());
            }
            Ok(())
        }
        Cmd::Rm { name, force } => rm(&name, force),
        Cmd::Setup => {
            if sign::ensure_entitled()? {
                eprintln!("lwm: signed");
            } else {
                eprintln!("lwm: already signed");
            }
            Ok(())
        }
        Cmd::Run { name } => vm::run(&Machine::new(&name)?),
    }
}

fn init(name: &str, cpus: u8, memory: u32, disk: u64, engine: &str, image: &str, image_dir: Option<PathBuf>) -> Result<()> {
    let m = Machine::new(name)?;
    if m.exists() {
        bail!("machine {name:?} already exists");
    }
    if engine != "docker" && engine != "podman" {
        bail!("--engine must be docker or podman");
    }
    if cpus == 0 || memory < 1024 {
        bail!("need at least 1 CPU and 1024 MiB");
    }
    m.check_socket_paths()?;
    let _hold = image::hold(&config::home())?; // until config.toml names the image
    let (image_ref, id) = match image_dir {
        Some(d) => (format!("dir:{}", d.display()), image::import_dir(&d)?),
        None => (image.to_string(), image::pull(image)?),
    };
    let img = image::Image::open(&id)?;
    std::fs::create_dir_all(&m.dir)?;
    // sparse: the guest formats it on first boot
    std::fs::File::create(m.data_disk())?.set_len(disk << 30)?;
    Config::new(cpus, memory, disk, engine, &image_ref, &id).save(&m.config_path())?;
    eprintln!("created machine {name} ({cpus} CPUs, {memory} MiB, {engine}, image {})", img.meta.version);
    eprintln!("settings: {}", m.config_path().display());
    if which("docker") {
        let ctx = format!("lwm-{name}");
        let ok = Command::new("docker")
            .args(["context", "create", &ctx, "--docker"])
            .arg(format!("host=unix://{}", m.docker_sock().display()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            eprintln!("docker context {ctx} created; use it with `docker context use {ctx}`");
        }
    }
    Ok(())
}

fn which(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
        .unwrap_or(false)
}

fn engine_ready(m: &Machine) -> bool {
    http::request(&m.docker_sock(), "GET", "/_ping", None, Duration::from_secs(2)).ok().map(|r| r.0) == Some(200)
}

/// What has to be right before a machine starts. Also names the settings that do nothing.
fn check_start(m: &Machine, cfg: &Config) -> Result<()> {
    if sign::ensure_entitled()? {
        sign::reexec();
    }
    cfg.check_mounts().with_context(|| format!("mounts in {}", m.config_path().display()))?;
    vm::find_gvproxy(cfg)?;
    for s in m.ignored_settings() {
        eprintln!("lwm: warning: {}: {s}", m.config_path().display());
    }
    Ok(())
}

/// Switch to `id` and start; go back to the current image if it doesn't come up. `hold`
/// keeps both images until it's clear which one the machine uses.
fn start_with(m: &Machine, cfg: &Config, id: &str, hold: image::Hold) -> Result<()> {
    let (old, new) = (upgrade::version(&cfg.image_id), upgrade::version(id));
    eprintln!("upgrading {} from image {old} to {new}", m.name);
    upgrade::set_image(m, id)?;
    upgrade::clear_pending(m);
    let Err(e) = boot(m, true) else {
        drop(hold);
        upgrade::prune();
        return Ok(());
    };
    eprintln!("lwm: image {new} did not start: {e:#}");
    eprintln!("lwm: its log will be in {}", m.old_log_file().display());
    eprintln!("lwm: going back to image {old}");
    upgrade::mark_bad(m, id);
    upgrade::set_image(m, &cfg.image_id)?;
    drop(hold);
    upgrade::prune();
    boot(m, false)
}

fn upgrade(name: &str) -> Result<()> {
    let m = Machine::new(name)?;
    let cfg = m.config()?;
    let hold = image::hold(&config::home())?;
    let id = upgrade::fetch(&cfg)?;
    if id == cfg.image_id {
        drop(hold);
        upgrade::prune();
        eprintln!("{name} already has the newest image ({})", upgrade::version(&id));
        return Ok(());
    }
    check_start(&m, &cfg)?;
    let running = m.pid().is_some();
    if running {
        stop(&m)?;
    }
    start_with(&m, &cfg, &id, hold)?;
    // started even if it was stopped, to be sure the new image works
    if !running {
        stop(&m)?;
    }
    if m.config()?.image_id != id {
        bail!("{name} still uses image {}", upgrade::version(&cfg.image_id));
    }
    Ok(())
}

fn start(name: &str, foreground: bool) -> Result<()> {
    let m = Machine::new(name)?;
    let cfg = m.config()?;
    if let Some(pid) = m.pid() {
        bail!("machine {name} is already running (pid {pid})");
    }
    check_start(&m, &cfg)?;
    if foreground {
        new_log(&m);
        let exe = std::env::current_exe()?;
        let err = Command::new(exe).args(["__run", name]).exec();
        bail!("exec: {err}");
    }
    match upgrade::pending(&m, &cfg) {
        Some(id) => start_with(&m, &cfg, &id, image::hold(&config::home())?),
        None => boot(&m, false),
    }
}

/// Start the VM process and wait for the engine. With `cleanup`, a VM that doesn't
/// come up is stopped again instead of being left for inspection.
fn boot(m: &Machine, cleanup: bool) -> Result<()> {
    let mut child = spawn_vm(m)?;
    let r = wait_ready(m, &mut child);
    if r.is_err() && cleanup {
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let t = Instant::now();
        while child.try_wait()?.is_none() {
            if t.elapsed() > Duration::from_secs(35) {
                child.kill()?;
                child.wait()?;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = std::fs::remove_file(m.pid_file());
    }
    r
}

/// Each boot gets its own lwm.log. The one before it stays, as it may tell why a VM is gone.
fn new_log(m: &Machine) {
    let _ = std::fs::rename(m.log_file(), m.old_log_file());
}

fn spawn_vm(m: &Machine) -> Result<Child> {
    let exe = std::env::current_exe()?;
    new_log(m);
    let log = std::fs::OpenOptions::new().append(true).create(true).open(m.log_file())?;
    let mut cmd = Command::new(exe);
    cmd.args(["__run", &m.name]).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().context("starting the VM process")
}

fn wait_ready(m: &Machine, child: &mut Child) -> Result<()> {
    let name = &m.name;
    eprint!("starting {name}");
    let t = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        if let Some(st) = child.try_wait()? {
            eprintln!();
            bail!("the VM process exited ({st}); see `lwm logs {name}`");
        }
        if m.guest_up() && engine_ready(m) {
            break;
        }
        if t.elapsed() > Duration::from_secs(90) {
            eprintln!();
            bail!("the engine did not come up in 90 s; see `lwm logs {name}`");
        }
        if t.elapsed().as_millis() % 2000 < 250 {
            eprint!(".");
        }
    }
    eprintln!(" ready in {:.1} s", t.elapsed().as_secs_f32());
    eprintln!("export DOCKER_HOST=unix://{}", m.docker_sock().display());
    Ok(())
}

fn stop(m: &Machine) -> Result<()> {
    let Some(pid) = m.pid() else {
        eprintln!("{} is not running", m.name);
        return Ok(());
    };
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let t = Instant::now();
    loop {
        // if this process started the VM (lwm upgrade), reap it: a zombie looks alive
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        // not m.pid(), which misses a VM that is still exiting and may have its disk open
        if unsafe { libc::kill(pid, 0) } != 0 {
            break;
        }
        if t.elapsed() > Duration::from_secs(40) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            bail!("{} did not stop in 40 s; killed it", m.name);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_file(m.pid_file());
    eprintln!("stopped {} in {:.1} s", m.name, t.elapsed().as_secs_f32());
    Ok(())
}

fn list() -> Result<()> {
    println!("{:<16} {:<9} {:>4} {:>8} {:<7} DOCKER_HOST", "NAME", "STATE", "CPUS", "MEMORY", "ENGINE");
    for n in config::list_machines() {
        let m = Machine::new(&n)?;
        let c = m.config()?;
        let state = if m.pid().is_some() { "running" } else { "stopped" };
        println!(
            "{:<16} {:<9} {:>4} {:>6}Mi {:<7} unix://{}",
            n,
            state,
            c.cpus,
            c.memory_mib,
            c.engine,
            m.docker_sock().display()
        );
    }
    Ok(())
}

fn shell(name: &str, interactive: bool, cmd: Vec<String>) -> Result<()> {
    let m = Machine::new(name)?;
    m.config()?;
    if m.pid().is_none() {
        bail!("{name} is not running; start it with `lwm start {name}`");
    }
    if cmd.is_empty() {
        return guest::session(&m.sock("shell.sock"));
    }
    let line = cmd.join(" ");
    // Only with -i: a script's or CI job's stdin may never reach EOF.
    let mut input = Vec::new();
    if interactive {
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut input)?;
    }
    let stdin = if input.is_empty() { None } else { Some(input.as_slice()) };
    let code = guest::exec(&m.sock("exec.sock"), &line, stdin, &mut std::io::stdout())?;
    std::process::exit(code);
}

fn rm(name: &str, force: bool) -> Result<()> {
    let m = Machine::new(name)?;
    m.config()?;
    if m.pid().is_some() {
        if !force {
            bail!("{name} is running; stop it first or use --force");
        }
        stop(&m)?;
    }
    std::fs::remove_dir_all(&m.dir)?;
    upgrade::prune();
    if which("docker") {
        let _ = Command::new("docker")
            .args(["context", "rm", "-f", &format!("lwm-{name}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    eprintln!("removed {name}");
    Ok(())
}

/// The forwarder's record of published and failed ports; empty before it has written one.
fn ports_doc(m: &Machine) -> Result<serde_json::Value> {
    Ok(match std::fs::read(m.sock("ports.json")) {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(_) => serde_json::json!({}),
    })
}

fn ports(name: &str) -> Result<()> {
    let m = Machine::new(name)?;
    m.config()?;
    if m.pid().is_none() {
        bail!("{name} is not running");
    }
    let doc = ports_doc(&m)?;
    let show = |v: &serde_json::Value| {
        let host = v["host"].as_str().unwrap_or("");
        let host = if host.starts_with(':') { format!("*{host}") } else { host.to_string() };
        format!("{:<22} {:<4}", host, v["proto"].as_str().unwrap_or(""))
    };
    println!("{:<22} {:<4} STATUS", "HOST", "PROTO");
    for v in doc["published"].as_array().into_iter().flatten() {
        println!("{} published", show(v));
    }
    let mut failed = false;
    for v in doc["failed"].as_array().into_iter().flatten() {
        println!("{} FAILED: {}", show(v), v["error"].as_str().unwrap_or(""));
        failed = true;
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}
