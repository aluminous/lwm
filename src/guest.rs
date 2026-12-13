//! Host side of the guest channels (see image/rootfs/usr/lib/lwm):
//! vsock 1024 runs one command per connection, vsock 1025 is an interactive pty shell.

use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

const MARKER: &[u8] = b"\x1e\x1elwm-exit:";

/// Run `cmd` with bash in the guest. Output goes to `out`; returns the exit status.
/// `stdin`, if given, is the command's whole standard input. It's sent in-band
/// because libkrun turns a host-side half-close into a full close.
pub fn exec(sock: &Path, cmd: &str, stdin: Option<&[u8]>, out: &mut dyn Write) -> Result<i32> {
    let mut s = UnixStream::connect(sock).with_context(|| format!("connecting to {}", sock.display()))?;
    let input = stdin.map(base64).unwrap_or_default();
    s.write_all(format!("{}\n{input}\n", base64(cmd.as_bytes())).as_bytes())?;
    // Pass output through, holding back anything that could be the start of the exit marker.
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = s.read(&mut buf)?;
        if n == 0 {
            out.write_all(&pending)?;
            out.flush()?;
            return Ok(255); // connection closed without a status (e.g. the guest powered off)
        }
        pending.extend_from_slice(&buf[..n]);
        if let Some(i) = find(&pending, MARKER) {
            let rest = &pending[i + MARKER.len()..];
            if let Some(end) = rest.iter().position(|&b| b == 0x1e) {
                out.write_all(&pending[..i])?;
                out.flush()?;
                let code = std::str::from_utf8(&rest[..end]).ok().and_then(|s| s.parse().ok()).unwrap_or(255);
                return Ok(code);
            }
            continue; // marker incomplete: read more
        }
        let keep = partial_suffix(&pending, MARKER);
        let flush = pending.len() - keep;
        out.write_all(&pending[..flush])?;
        out.flush()?;
        pending.drain(..flush);
    }
}

/// Run a command and return its output as a string.
pub fn exec_output(sock: &Path, cmd: &str) -> Result<(i32, String)> {
    let mut v = Vec::new();
    let code = exec(sock, cmd, None, &mut v)?;
    Ok((code, String::from_utf8_lossy(&v).into_owned()))
}

/// Attach the local terminal to a login shell in the guest.
pub fn session(sock: &Path) -> Result<()> {
    let mut s = UnixStream::connect(sock).with_context(|| format!("connecting to {}", sock.display()))?;
    let (rows, cols) = term_size();
    let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into());
    s.write_all(format!("{rows} {cols} {term}\n").as_bytes())?;
    let _raw = RawMode::enable();
    let mut w = s.try_clone()?;
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if w.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = w.shutdown(std::net::Shutdown::Write);
    });
    let mut out = std::io::stdout();
    let mut buf = [0u8; 65536];
    loop {
        let n = s.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        out.flush()?;
    }
    Ok(())
}

fn term_size() -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_row > 0 {
        (ws.ws_row, ws.ws_col)
    } else {
        (24, 80)
    }
}

struct RawMode(Option<libc::termios>);

impl RawMode {
    fn enable() -> RawMode {
        unsafe {
            if libc::isatty(0) == 0 {
                return RawMode(None);
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return RawMode(None);
            }
            let orig = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            RawMode(Some(orig))
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(t) = self.0 {
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
        }
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

/// Length of the longest suffix of `h` that is a proper prefix of `n`.
fn partial_suffix(h: &[u8], n: &[u8]) -> usize {
    (1..n.len().min(h.len() + 1)).rev().find(|&k| h[h.len() - k..] == n[..k]).unwrap_or(0)
}

pub fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let v = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(T[(v >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn b64() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"echo 'hi' $X"), "ZWNobyAnaGknICRY");
    }
    #[test]
    fn suffix() {
        assert_eq!(partial_suffix(b"abc\x1e", MARKER), 1);
        assert_eq!(partial_suffix(b"abc\x1e\x1elwm", MARKER), 5);
        assert_eq!(partial_suffix(b"abc", MARKER), 0);
    }
}
