//! Cover art: `mpris:artUrl` is a `file://` path (Chrome writes a temporary
//! file, local players point at the album folder) or an `https://` URL
//! (Spotify's `i.scdn.co`). Either way it is copied into
//! `$XDG_CACHE_HOME/tannoy/art/`, so the bar's image module and the drawer
//! read a stable file that outlives the player's own temporary one. A
//! download is named after its URL, a local file after its contents: a
//! player that writes the same picture to a new file for every track gives
//! the same path, and one that writes a new picture over the same file
//! gives a new one.
//!
//! Any player, and through a browser any web page, chooses this URL and what
//! is behind it. Only a regular file or an `http(s)` answer is read, at most
//! [`MAX_BYTES`], and only a picture whose header says it is smaller than
//! [`MAX_SIDE`] and [`MAX_PIXELS`] is kept: the programs that draw it
//! (waybar through gdk-pixbuf) abort on a huge one.
//!
//! Fetching runs on a helper thread in the daemon with a timeout; nothing
//! here is ever called from the bar's stream.

use anyhow::{Context, Result, anyhow};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Larger than this is not cover art.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Files kept in the cache; older ones are pruned after each fetch.
pub const KEEP: usize = 200;
/// And their size together.
pub const KEEP_BYTES: u64 = 100 * 1024 * 1024;
/// Widest or tallest picture kept, in pixels.
pub const MAX_SIDE: u32 = 8192;
/// Most pixels in a picture kept (5000 x 5000).
pub const MAX_PIXELS: u64 = 25_000_000;
/// Redirects a download follows.
const REDIRECTS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    File(PathBuf),
    Http(String),
}

/// What an `artUrl` points at, or `None` for a scheme Tannoy cannot read.
pub fn source(url: &str) -> Option<Source> {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("file://") {
        // file:///path or file://localhost/path
        let path = rest.strip_prefix("localhost").unwrap_or(rest);
        if !path.starts_with('/') {
            return None;
        }
        return Some(Source::File(PathBuf::from(percent_decode(path))));
    }
    if url.starts_with('/') {
        return Some(Source::File(PathBuf::from(url)));
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return Some(Source::Http(url.to_string()));
    }
    None
}

/// Decodes `%20`-style escapes; a broken escape is kept as written.
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// FNV-1a, so a URL maps to the same file name in every version.
pub fn hash(s: &str) -> String {
    format!("{:016x}", fnv(s.as_bytes()))
}

/// The name of a local file's copy: its contents.
fn hash_bytes(b: &[u8]) -> String {
    format!("{:016x}-{:x}", fnv(b), b.len())
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The image type from its first bytes, as a file extension. Anything else
/// (an HTML error page, say) is not art.
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"GIF8") {
        Some("gif")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else {
        None
    }
}

/// The picture's width and height from its header, or `None` when it has no
/// size that can be read.
pub fn dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32);
    let le16 = |i: usize| Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32);
    let le24 = |i: usize| Some(le16(i)? | (*b.get(i + 2)? as u32) << 16);
    let be32 = |i: usize| Some(be16(i)? << 16 | be16(i + 2)?);
    let le32 = |i: usize| Some(le16(i)? | le16(i + 2)? << 16);
    match sniff(b)? {
        "png" => (b.get(12..16)? == b"IHDR").then_some((be32(16)?, be32(20)?)),
        "gif" => Some((le16(6)?, le16(8)?)),
        "bmp" if le32(14)? == 12 => Some((le16(18)?, le16(20)?)),
        // The height is negative for a picture stored top down.
        "bmp" => Some((
            (le32(18)? as i32).unsigned_abs(),
            (le32(22)? as i32).unsigned_abs(),
        )),
        "webp" => match b.get(12..16)? {
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            b"VP8L" => {
                let bits = le32(21)?;
                Some(((bits & 0x3fff) + 1, (bits >> 14 & 0x3fff) + 1))
            }
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            _ => None,
        },
        "jpg" => {
            let mut i = 2;
            loop {
                if *b.get(i)? != 0xff {
                    return None;
                }
                match *b.get(i + 1)? {
                    // Fill bytes before a marker.
                    0xff => i += 1,
                    // Markers without a length.
                    0x01 | 0xd0..=0xd8 => i += 2,
                    // A frame header, whichever kind.
                    0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                        return Some((be16(i + 7)?, be16(i + 5)?));
                    }
                    // The picture's data before any frame header.
                    0xd9 | 0xda => return None,
                    _ => i += 2 + be16(i + 2)? as usize,
                }
            }
        }
        _ => None,
    }
}

/// The picture's file extension, or why it is not kept.
fn check(url: &str, bytes: &[u8]) -> Result<&'static str> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(anyhow!("larger than {} MB", MAX_BYTES / 1024 / 1024));
    }
    let short = crate::text::short(url);
    let ext = sniff(bytes).ok_or_else(|| anyhow!("{short} is not an image"))?;
    let (w, h) = dimensions(bytes).ok_or_else(|| anyhow!("{short} has no size"))?;
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || w as u64 * h as u64 > MAX_PIXELS {
        return Err(anyhow!("{w} x {h} pixels is not cover art"));
    }
    Ok(ext)
}

const EXTENSIONS: [&str; 5] = ["png", "jpg", "webp", "gif", "bmp"];

fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    EXTENSIONS
        .iter()
        .map(|e| dir.join(format!("{name}.{e}")))
        .find(|p| p.exists())
}

/// An already cached copy of this URL's art, without touching anything but
/// the cache: a local file is never looked at here (it may be on a mount that
/// hangs), so it is never found.
pub fn cached(dir: &Path, url: &str) -> Option<PathBuf> {
    match source(url) {
        Some(Source::File(_)) => None,
        _ => find(dir, &hash(url)),
    }
}

fn read_limited(r: impl std::io::Read) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = vec![];
    r.take(MAX_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_BYTES {
        return Err(anyhow!("larger than {} MB", MAX_BYTES / 1024 / 1024));
    }
    Ok(buf)
}

/// Reads a regular file. Anything else (a FIFO nobody writes to, a device)
/// could block for good or never end.
fn read_file(p: &Path) -> Result<Vec<u8>> {
    let regular = |m: std::fs::Metadata| {
        m.is_file()
            .then_some(())
            .ok_or_else(|| anyhow!("{} is not a file", p.display()))
    };
    regular(std::fs::metadata(p).with_context(|| p.display().to_string())?)?;
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NONBLOCK);
    }
    let f = open.open(p).with_context(|| p.display().to_string())?;
    regular(f.metadata()?)?;
    read_limited(f)
}

/// An address on this machine or its own network.
fn private(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                // Carrier-grade NAT, which VPN meshes use too.
                || (v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64)
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => private(IpAddr::V4(v4)),
            None => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
            }
        },
    }
}

/// The host and port of an `http(s)` URL.
fn host(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let authority = rest.split(['/', '?', '#', '\\']).next()?;
    let authority = authority.rsplit('@').next()?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (h, tail) = v6.split_once(']')?;
            (
                h,
                tail.strip_prefix(':')
                    .map_or(Some(port), |p| p.parse().ok())?,
            )
        }
        None => match authority.split_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (authority, port),
        },
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// The URL's host is on this machine or its own network (a media server's
/// covers usually are).
fn local(url: &str) -> bool {
    use std::net::ToSocketAddrs;
    host(url)
        .and_then(|h| h.to_socket_addrs().ok())
        .is_some_and(|mut a| a.any(|a| private(a.ip())))
}

/// Where a redirect from `from` goes, when it may be followed: a cover out
/// on the internet must not send the daemon to something on this machine or
/// its network.
fn redirect(from: &str, to: &str) -> Result<String> {
    let to = to.trim();
    let next = if to.contains("://") {
        to.to_string()
    } else {
        let (scheme, rest) = from.split_once("://").unwrap_or(("https", from));
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        match to.strip_prefix("//") {
            Some(other) => format!("{scheme}://{other}"),
            None if to.starts_with('/') => format!("{scheme}://{authority}{to}"),
            None => {
                let path = rest[authority.len()..]
                    .split(['?', '#'])
                    .next()
                    .unwrap_or("");
                let dir = path.rfind('/').map_or("/", |i| &path[..=i]);
                format!("{scheme}://{authority}{dir}{to}")
            }
        }
    };
    if !matches!(source(&next), Some(Source::Http(_))) {
        return Err(anyhow!("redirected to something that is not http"));
    }
    if local(&next) && !local(from) {
        return Err(anyhow!("redirected from the internet into this network"));
    }
    Ok(next)
}

fn download(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    let deadline = std::time::Instant::now() + timeout;
    let mut url = url.to_string();
    for _ in 0..=REDIRECTS {
        let config = ureq::Agent::config_builder();
        // macOS builds ureq with the system's TLS instead of rustls.
        #[cfg(target_os = "macos")]
        let config = config.tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .build(),
        );
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let agent: ureq::Agent = config
            .timeout_global(Some(left.max(Duration::from_millis(1))))
            .max_redirects(0)
            .max_redirects_will_error(false)
            .user_agent(concat!("tannoy/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        let mut resp = agent.get(&url).call()?;
        if resp.status().is_redirection() {
            let to = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("a redirect to nowhere"))?;
            url = redirect(&url, to)?;
            continue;
        }
        return Ok(resp
            .body_mut()
            .with_config()
            .limit(MAX_BYTES)
            .read_to_vec()?);
    }
    Err(anyhow!("more than {REDIRECTS} redirects"))
}

/// Copies or downloads the art into `dir` and returns the cached path.
/// Blocking: call it from a helper thread.
pub fn fetch(dir: &Path, url: &str, timeout: Duration) -> Result<PathBuf> {
    if let Some(p) = cached(dir, url) {
        return Ok(p);
    }
    match source(url).ok_or_else(|| anyhow!("unsupported art URL {}", crate::text::short(url)))? {
        Source::File(p) => {
            let bytes = read_file(&p)?;
            let name = hash_bytes(&bytes);
            match find(dir, &name) {
                Some(have) => {
                    touch(&have);
                    Ok(have)
                }
                None => keep(dir, url, &name, &bytes),
            }
        }
        Source::Http(u) => store(dir, url, &download(&u, timeout)?),
    }
}

/// Marks a cached file as just used, so pruning keeps it.
fn touch(p: &Path) {
    if let Ok(f) = std::fs::File::options().append(true).open(p) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

/// Caches an image under `url`'s key and returns its path. For a source
/// that hands over the image itself (SMTC on Windows) under a made-up key
/// that [`cached`] then finds.
pub fn store(dir: &Path, url: &str, bytes: &[u8]) -> Result<PathBuf> {
    keep(dir, url, &hash(url), bytes)
}

fn keep(dir: &Path, url: &str, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let ext = check(url, bytes)?;
    crate::paths::private_dir(dir)?;
    let path = dir.join(format!("{name}.{ext}"));
    // Two tracks can fetch the same picture at once.
    let tmp = dir.join(format!(".{name}.{:?}.tmp", std::thread::current().id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)?;
    prune(dir, KEEP, KEEP_BYTES);
    Ok(path)
}

/// Keeps the newest files, at most `keep` of them and `bytes` together.
pub fn prune(dir: &Path, keep: usize, bytes: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            if !m.is_file() {
                return None;
            }
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let mut total = 0;
    for (i, (_, len, p)) in files.into_iter().enumerate() {
        total += len;
        // The newest stays, whatever its size.
        if i > 0 && (i >= keep || total > bytes) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Icon names to try for a player's app icon.
pub fn icon_names(desktop_entry: Option<&str>, key: &str, name: &str) -> Vec<String> {
    let mut v = vec![];
    if let Some(e) = desktop_entry {
        v.push(e.to_string());
    }
    v.push(key.to_string());
    let n = name.to_ascii_lowercase().replace(' ', "-");
    if !v.contains(&n) {
        v.push(n);
    }
    // Chrome registers as `chromium` and names itself "Chrome".
    if key == "chromium" || name == "Chrome" {
        v.push("google-chrome".into());
        v.push("chromium".into());
    }
    v.dedup();
    v
}

/// A player's app icon from the hicolor theme or pixmaps, for
/// `art.fallback = "player"`.
pub fn player_icon(names: &[String]) -> Option<PathBuf> {
    let roots = ["/usr/share/icons/hicolor", "/usr/local/share/icons/hicolor"];
    let sizes = ["256x256", "128x128", "512x512", "96x96", "64x64", "48x48"];
    let home_icons = crate::paths::home().join(".local/share/icons/hicolor");
    for n in names {
        for root in roots
            .iter()
            .map(PathBuf::from)
            .chain(std::iter::once(home_icons.clone()))
        {
            for s in sizes {
                let p = root.join(s).join("apps").join(format!("{n}.png"));
                if p.exists() {
                    return Some(p);
                }
            }
        }
        let p = PathBuf::from("/usr/share/pixmaps").join(format!("{n}.png"));
        if p.exists() {
            return Some(p);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources() {
        assert_eq!(
            source("file:///tmp/.com.google.Chrome.i7T45d"),
            Some(Source::File("/tmp/.com.google.Chrome.i7T45d".into()))
        );
        assert_eq!(
            source("file:///home/n/Music/Daft%20Punk/cover.jpg"),
            Some(Source::File("/home/n/Music/Daft Punk/cover.jpg".into()))
        );
        assert_eq!(
            source("file://localhost/a.png"),
            Some(Source::File("/a.png".into()))
        );
        assert_eq!(
            source("https://i.scdn.co/image/ab67616d0000b273"),
            Some(Source::Http(
                "https://i.scdn.co/image/ab67616d0000b273".into()
            ))
        );
        assert_eq!(source("data:image/png;base64,AAAA"), None);
        assert_eq!(source(""), None);
    }

    #[test]
    fn decoding() {
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("caf%C3%A9"), "café");
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff(&[0x89, b'P', b'N', b'G', 13, 10]), Some("png"));
        assert_eq!(sniff(&[0xff, 0xd8, 0xff, 0xe0]), Some("jpg"));
        assert_eq!(sniff(b"RIFF\x10\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(sniff(b"<!doctype html>"), None);
    }

    #[test]
    fn hashes_are_stable() {
        assert_eq!(hash(""), "cbf29ce484222325");
        assert_eq!(hash("a"), "af63dc4c8601ec8c");
    }

    #[test]
    fn stores_handed_over_images_under_their_key() {
        let dir = std::env::temp_dir().join(format!("tannoy-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = "smtc:Spotify.exe\u{1f}Song";
        assert_eq!(cached(&dir, key), None);
        let got = store(&dir, key, &jpg(500, 500)).unwrap();
        assert_eq!(got.extension().unwrap(), "jpg");
        assert_eq!(cached(&dir, key), Some(got));
        assert!(store(&dir, "smtc:x", b"<html>").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 0, 0, 13];
        b.extend(b"IHDR");
        b.extend(w.to_be_bytes());
        b.extend(h.to_be_bytes());
        b.extend([8, 2, 0, 0, 0]);
        b
    }

    fn jpg(w: u16, h: u16) -> Vec<u8> {
        // SOI, an APP0 to step over, a fill byte, then SOF2 (progressive).
        let mut b = vec![
            0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xff, 0xc2, 0, 17, 8,
        ];
        b.extend(h.to_be_bytes());
        b.extend(w.to_be_bytes());
        b
    }

    #[test]
    fn picture_sizes() {
        assert_eq!(dimensions(&png(640, 480)), Some((640, 480)));
        assert_eq!(dimensions(&jpg(640, 480)), Some((640, 480)));
        assert_eq!(dimensions(b"GIF89a\x40\x01\xf0\x00"), Some((320, 240)));
        let mut bmp = b"BM".to_vec();
        bmp.resize(14, 0);
        bmp.extend(40u32.to_le_bytes());
        bmp.extend(32i32.to_le_bytes());
        bmp.extend((-64i32).to_le_bytes());
        assert_eq!(dimensions(&bmp), Some((32, 64)));
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        webp.extend([0x7f, 2, 0, 0xdf, 1, 0]);
        assert_eq!(dimensions(&webp), Some((640, 480)));
        let mut lossless = b"RIFF\0\0\0\0WEBPVP8L\x0a\0\0\0\x2f".to_vec();
        lossless.extend((639u32 | 479 << 14).to_le_bytes());
        assert_eq!(dimensions(&lossless), Some((640, 480)));
        let mut lossy = b"RIFF\0\0\0\0WEBPVP8 \x0a\0\0\0\0\0\0\x9d\x01\x2a".to_vec();
        lossy.extend([0x80, 2, 0xe0, 1]);
        assert_eq!(dimensions(&lossy), Some((640, 480)));
        for cut in [
            &png(1, 1)[..20],
            &jpg(1, 1)[..12],
            b"GIF89a",
            b"BM",
            b"\xff\xd8\xff\xda",
        ] {
            assert_eq!(dimensions(cut), None);
        }
    }

    #[test]
    fn huge_pictures_are_not_art() {
        assert!(check("u", &png(5000, 5000)).is_ok());
        for b in [png(24000, 24000), png(9000, 1), png(0, 5), jpg(6000, 6000)] {
            assert!(check("u", &b).is_err());
        }
    }

    #[test]
    fn redirects_stay_off_this_network() {
        let to = |t| redirect("http://93.184.216.34/a/b.png?x", t).map_err(|e| e.to_string());
        assert_eq!(to("/c.png"), Ok("http://93.184.216.34/c.png".into()));
        assert_eq!(to("c.png"), Ok("http://93.184.216.34/a/c.png".into()));
        assert_eq!(to("//1.1.1.1/c"), Ok("http://1.1.1.1/c".into()));
        for bad in [
            "http://127.0.0.1:8001/admin",
            "http://[::1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest",
            "http://user@10.0.0.1/",
            "file:///etc/passwd",
        ] {
            assert!(to(bad).is_err(), "{bad}");
        }
        // A media server on the same network may move its covers around.
        assert!(redirect("http://192.168.1.5:8096/a", "http://192.168.1.6/b").is_ok());
        assert_eq!(host("https://u:p@h:8/x"), Some(("h".into(), 8)));
        assert_eq!(host("http://[::1]/"), Some(("::1".into(), 80)));
    }

    // `file://` URLs carry Unix paths: MPRIS players write them.
    #[cfg(unix)]
    #[test]
    fn copies_a_local_file_and_rejects_non_images() {
        let dir = std::env::temp_dir().join(format!("tannoy-art-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("cover one.png");
        std::fs::write(&src, png(10, 10)).unwrap();
        let url = format!("file://{}", dir.join("cover%20one.png").display());
        let cache = dir.join("cache");
        let get = |url: &str| fetch(&cache, url, Duration::from_secs(1));
        let got = get(&url).unwrap();
        assert_eq!(got.extension().unwrap(), "png");
        // The player's file is only looked at by a fetch.
        assert_eq!(cached(&cache, &url), None);
        // The same picture under another name is the same cover.
        let copy = dir.join("copy");
        std::fs::copy(&src, &copy).unwrap();
        assert_eq!(get(copy.to_str().unwrap()).unwrap(), got);
        // Another picture written over the same file is another cover.
        std::fs::write(&src, png(11, 10)).unwrap();
        assert_ne!(get(&url).unwrap(), got);
        let bad = dir.join("x.png");
        std::fs::write(&bad, b"not an image").unwrap();
        assert!(get(&format!("file://{}", bad.display())).is_err());
        // Neither of these may block.
        let fifo = dir.join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(get(fifo.to_str().unwrap()).is_err());
        assert!(get("/dev/zero").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruning_keeps_the_newest() {
        let dir = std::env::temp_dir().join(format!("tannoy-prune-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..5 {
            std::fs::write(dir.join(format!("{i}.png")), [i]).unwrap();
        }
        prune(&dir, 3, 1000);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        prune(&dir, 3, 2);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        prune(&dir, 3, 0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chrome_icon_names() {
        let n = icon_names(None, "chromium", "Chrome");
        assert!(n.contains(&"google-chrome".to_string()));
        assert_eq!(n[0], "chromium");
    }
}
