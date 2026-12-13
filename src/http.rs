//! Just enough HTTP/1.0 over unix sockets for the engine API and gvproxy's API.
//! HTTP/1.0 keeps Go servers from using chunked encoding, so bodies end at EOF.

use anyhow::{anyhow, bail, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

fn send(sock: &Path, method: &str, path: &str, body: Option<&str>) -> Result<BufReader<UnixStream>> {
    let mut s = UnixStream::connect(sock)?;
    let body = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.0\r\nHost: lwm\r\n");
    if !body.is_empty() {
        req += &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len());
    }
    req += "\r\n";
    req += body;
    s.write_all(req.as_bytes())?;
    Ok(BufReader::new(s))
}

fn read_head(r: &mut BufReader<UnixStream>) -> Result<u16> {
    let mut line = String::new();
    r.read_line(&mut line)?;
    let code: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| anyhow!("bad HTTP response: {line:?}"))?;
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    Ok(code)
}

/// One request; returns (status, body).
pub fn request(sock: &Path, method: &str, path: &str, body: Option<&str>, timeout: Duration) -> Result<(u16, String)> {
    let mut r = send(sock, method, path, body)?;
    r.get_ref().set_read_timeout(Some(timeout))?;
    let code = read_head(&mut r)?;
    let mut s = String::new();
    r.read_to_string(&mut s)?;
    Ok((code, s))
}

/// A streaming GET (e.g. /events): calls `f` for each line of the body until EOF or `f` returns false.
pub fn stream_lines(sock: &Path, path: &str, mut f: impl FnMut(&str) -> bool) -> Result<()> {
    let mut r = send(sock, "GET", path, None)?;
    let code = read_head(&mut r)?;
    if code != 200 {
        bail!("GET {path}: HTTP {code}");
    }
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let l = line.trim();
        if !l.is_empty() && !f(l) {
            return Ok(());
        }
    }
}
