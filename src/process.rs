//! What a process number from a PID file belongs to. The number outlives its process:
//! after a crash or a reboot, macOS may have given it to another program.

use std::path::Path;

/// The process number in `file`, if that process is running and `is_ours` accepts its
/// arguments.
pub fn from_pid_file(file: &Path, is_ours: impl Fn(&[String]) -> bool) -> Option<i32> {
    let pid: i32 = std::fs::read_to_string(file).ok()?.trim().parse().ok()?;
    is_ours(&args(pid)?).then_some(pid)
}

/// The arguments of a running process, its own name first. None if there is no such
/// process, it is exiting, or it runs as another user.
fn args(pid: i32) -> Option<Vec<String>> {
    // macOS's limit for arguments and environment (kern.argmax); a smaller buffer would
    // get only the end of them
    let mut buf = vec![0u8; 1 << 20];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let r = unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0)
    };
    if r != 0 {
        return None;
    }
    parse(&buf[..len])
}

/// KERN_PROCARGS2: the argument count, the program's path, padding, the arguments and
/// then the environment; each string ends with a NUL.
fn parse(b: &[u8]) -> Option<Vec<String>> {
    let (argc, b) = b.split_at_checked(4)?;
    let argc = usize::try_from(i32::from_ne_bytes(argc.try_into().ok()?)).ok()?;
    let b = &b[b.iter().position(|&c| c == 0)?..];
    let b = &b[b.iter().position(|&c| c != 0)?..];
    let args: Vec<String> = b.split(|&c| c == 0).take(argc).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    (args.len() == argc).then_some(args)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    /// A process with the arguments `args` after its name, which waits until its stdin
    /// closes. The first is also the name of the script it runs, in `dir`.
    pub fn spawn_with_args(dir: &Path, args: &[&str]) -> Child {
        std::fs::write(dir.join(args[0]), "echo ready\nread x\n").unwrap();
        let mut c = Command::new("/bin/bash")
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(c.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");
        c
    }

    #[test]
    fn args_of_this_process() {
        let own: Vec<String> = std::env::args().collect();
        assert_eq!(args(std::process::id() as i32), Some(own));
    }

    #[test]
    fn args_from_the_kernels_layout() {
        let b = |argc: i32, rest: &str| [&argc.to_ne_bytes()[..], rest.as_bytes()].concat();
        let v = |a: &[&str]| Some(a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(parse(&b(3, "/bin/lwm\0\0\0\0lwm\0__run\0default\0HOME=/\0")), v(&["lwm", "__run", "default"]));
        assert_eq!(parse(&b(3, "/bin/x\0x\0\0y\0HOME=/\0")), v(&["x", "", "y"]));
        for bad in [b(3, "/bin/x\0x\0"), b(1, "/bin/x"), b(1, "/bin/x\0\0"), b(-1, "/bin/x\0x\0"), vec![0; 3], vec![]] {
            assert_eq!(parse(&bad), None);
        }
    }
}
