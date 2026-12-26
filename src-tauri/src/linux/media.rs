//! Clips for the built-in player, over HTTP on this computer only.
//!
//! WebKitGTK stalls a few seconds into a video that comes through the app's
//! own `asset:` protocol; a plain HTTP server with byte ranges is what its
//! media player is made for. It listens on the loopback address, on a port
//! the system picks, and answers only addresses that start with a random key
//! made at every start. It gives out what the webview may show anyway: media
//! in the clips and screenshots folders, thumbnails and extracted tracks.

use crate::state::AppState;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use tauri::{AppHandle, Manager};

static BASE: OnceLock<String> = OnceLock::new();

/// What a file's encoded path is appended to; empty when there is no server.
pub fn base() -> &'static str {
    BASE.get().map_or("", String::as_str)
}

pub fn start(app: &AppHandle) {
    let res = (|| -> std::io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut key = [0u8; 16];
        File::open("/dev/urandom")?.read_exact(&mut key)?;
        let key: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let _ = BASE.set(format!("http://127.0.0.1:{}/{key}/", listener.local_addr()?.port()));
        let app = app.clone();
        std::thread::Builder::new().name("gc-media".into()).spawn(move || {
            for stream in listener.incoming().flatten() {
                let (app, key) = (app.clone(), key.clone());
                let _ = std::thread::Builder::new().name("gc-media".into()).spawn(move || {
                    // A player that is gone ends the write: nothing to report.
                    let _ = serve(&app, &key, stream);
                });
            }
        })?;
        Ok(())
    })();
    if let Err(e) = res {
        log::warn!("media server: {e}; clips go through the asset protocol");
    }
}

fn serve(app: &AppHandle, key: &str, stream: TcpStream) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut out = stream.try_clone()?;
    let mut input = BufReader::new(stream);
    // Requests follow each other on a connection.
    loop {
        input.get_ref().set_read_timeout(Some(Duration::from_secs(60)))?;
        let Some(request) = read_request(&mut input)? else { return Ok(()) };
        let file = request.path.strip_prefix('/').and_then(|p| p.strip_prefix(key)?.strip_prefix('/')).and_then(decode).map(PathBuf::from).filter(|p| allowed(app, p)).and_then(|p| Some((File::open(&p).ok()?, p)));
        let Some((mut file, path)) = file else {
            write!(out, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
            continue;
        };
        let size = file.metadata()?.len();
        let range = request.range.as_deref().map(|r| parse_range(r, size));
        let (status, from, to) = match range {
            Some(None) => {
                write!(out, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\n\r\n")?;
                continue;
            }
            Some(Some((from, to))) => ("206 Partial Content", from, to),
            None => ("200 OK", 0, size),
        };
        write!(
            out,
            "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\n",
            content_type(&path),
            to - from
        )?;
        if request.range.is_some() {
            write!(out, "Content-Range: bytes {from}-{}/{size}\r\n", to.saturating_sub(1))?;
        }
        write!(out, "\r\n")?;
        if request.head {
            continue;
        }
        file.seek(SeekFrom::Start(from))?;
        std::io::copy(&mut file.take(to - from), &mut out)?;
    }
}

struct Request {
    head: bool,
    path: String,
    range: Option<String>,
}

/// None at the end of the connection, or for anything but GET and HEAD.
fn read_request(input: &mut impl BufRead) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    // Bounded: nobody but the player should be talking to it.
    let mut left = 32 * 1024u64;
    let mut next = |line: &mut String| -> std::io::Result<bool> {
        line.clear();
        let n = input.by_ref().take(left).read_line(line)? as u64;
        left = left.saturating_sub(n);
        Ok(n > 0 && line.ends_with('\n'))
    };
    if !next(&mut line)? {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or("").to_string());
    if method != "GET" && method != "HEAD" {
        return Ok(None);
    }
    let head = method == "HEAD";
    let mut range = None;
    loop {
        if !next(&mut line)? {
            return Ok(None);
        }
        let header = line.trim_end();
        if header.is_empty() {
            return Ok(Some(Request { head, path, range }));
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("range") {
                range = Some(value.trim().to_string());
            }
        }
    }
}

/// "bytes=100-199", "bytes=100-", "bytes=-100" as [from, to). None when it
/// lies outside the file.
fn parse_range(range: &str, size: u64) -> Option<(u64, u64)> {
    let (from, to) = range.strip_prefix("bytes=")?.split(',').next()?.trim().split_once('-')?;
    let (from, to) = match (from, to) {
        ("", last) => (size.saturating_sub(last.parse().ok()?), size),
        (from, "") => (from.parse().ok()?, size),
        (from, to) => (from.parse().ok()?, to.parse::<u64>().ok()?.saturating_add(1).min(size)),
    };
    (from < to).then_some((from, to))
}

fn decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            out.push(b);
            continue;
        }
        let hex = [bytes.next()?, bytes.next()?];
        out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
    }
    String::from_utf8(out).ok()
}

/// Files the webview may show: links and ".." are resolved first.
fn allowed(app: &AppHandle, path: &Path) -> bool {
    let Ok(real) = path.canonicalize() else { return false };
    let st = app.state::<AppState>();
    let inside = |dir: &Path| dir.canonicalize().is_ok_and(|d| real.starts_with(d));
    if inside(st.library.thumbs_dir()) {
        return true;
    }
    let s = st.settings.read();
    crate::library::is_media(&real) && (inside(&s.clips_dir) || inside(&s.screenshots_dir))
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "m4a" => "audio/mp4",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 100)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 1000)));
        assert_eq!(parse_range("bytes=-10", 1000), Some((990, 1000)));
        assert_eq!(parse_range("bytes=500-5000", 1000), Some((500, 1000)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("nonsense", 1000), None);
    }

    #[test]
    fn requests() {
        let mut ok = std::io::Cursor::new("GET /k/%2Fa%20b.mp4 HTTP/1.1\r\nHost: x\r\nrange: bytes=1-2\r\n\r\n");
        let r = read_request(&mut ok).unwrap().unwrap();
        assert_eq!((r.head, r.path.as_str(), r.range.as_deref()), (false, "/k/%2Fa%20b.mp4", Some("bytes=1-2")));
        assert_eq!(decode("%2Fhome%2F%D0%B0.mp4").as_deref(), Some("/home/а.mp4"));
        assert_eq!(decode("%zz"), None);
        assert!(read_request(&mut std::io::Cursor::new("POST / HTTP/1.1\r\n\r\n")).unwrap().is_none());
        assert!(read_request(&mut std::io::Cursor::new("")).unwrap().is_none());
    }
}
