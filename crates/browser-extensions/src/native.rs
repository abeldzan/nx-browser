//! Chrome's native messaging: a desktop app's helper (password managers, download managers) that an extension
//! talks to over stdio, found through the host manifests Chrome-family browsers keep.

use anyhow::{bail, Context};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Chrome refuses bigger messages from a host.
const MAX_FROM_HOST: usize = 1024 * 1024;

/// The host program `name` that extension `id` may start, from the first manifest that names it.
pub fn find_host(name: &str, id: &str) -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let dirs = [
        home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts"),
        PathBuf::from("/Library/Google/Chrome/NativeMessagingHosts"),
        home.join("Library/Application Support/Chromium/NativeMessagingHosts"),
        PathBuf::from("/Library/Application Support/Chromium/NativeMessagingHosts"),
        home.join("Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts"),
        home.join("Library/Application Support/Microsoft Edge/NativeMessagingHosts"),
    ];
    find_host_in(&dirs, name, id)
}

/// Errors use Chrome's wording, which extensions match on.
fn find_host_in(dirs: &[PathBuf], name: &str, id: &str) -> anyhow::Result<PathBuf> {
    // The name becomes a file name, so only Chrome's `a.b_c` form gets near the disk.
    let valid = name.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
    if !valid {
        bail!("Invalid native messaging host name specified.");
    }
    let origin = format!("chrome-extension://{id}/");
    let mut forbidden = false;
    for dir in dirs {
        let Ok(text) = std::fs::read_to_string(dir.join(format!("{name}.json"))) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(path) = manifest["path"].as_str().map(PathBuf::from).filter(|path| path.is_absolute()) else {
            continue;
        };
        if manifest["allowed_origins"].as_array().is_some_and(|origins| origins.iter().any(|allowed| allowed == origin.as_str())) {
            return Ok(path);
        }
        forbidden = true;
    }
    if forbidden {
        bail!("Access to the specified native messaging host is forbidden.");
    }
    bail!("Specified native messaging host not found.")
}

/// Starts a host as Chrome does on macOS: the caller's origin as its one argument, run from its own folder.
pub fn spawn_host(path: &Path, id: &str) -> anyhow::Result<Child> {
    let mut command = Command::new(path);
    command.arg(format!("chrome-extension://{id}/")).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    if let Some(dir) = path.parent() {
        command.current_dir(dir);
    }
    command.spawn().with_context(|| format!("Failed to start native messaging host {}", path.display()))
}

/// One message: its length as a native-endian u32, then the JSON.
pub fn write_message(to: &mut impl Write, json: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(json.len()).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "message too long"))?;
    to.write_all(&len.to_ne_bytes())?;
    to.write_all(json)?;
    to.flush()
}

/// The next message from a host; None once it has closed its end.
pub fn read_message(from: &mut impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match from.read_exact(&mut len) {
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    let len = u32::from_ne_bytes(len) as usize;
    if len > MAX_FROM_HOST {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "native host message over 1 MB"));
    }
    let mut message = vec![0; len];
    from.read_exact(&mut message)?;
    Ok(Some(message))
}

/// `runtime.sendNativeMessage`: a fresh host process for one message and its first reply. Blocking.
pub fn native_request(path: &Path, id: &str, json: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut child = spawn_host(path, id)?;
    let result = (|| {
        write_message(child.stdin.as_mut().context("no host stdin")?, json)?;
        read_message(child.stdout.as_mut().context("no host stdout")?)?.context("Native host has exited.")
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_through_a_host() {
        let dir = std::env::temp_dir().join(format!("nx-native-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = dir.join("echo-host");
        std::fs::write(&host, "#!/bin/sh\nexec cat\n").unwrap();
        std::fs::set_permissions(&host, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(native_request(&host, "abc", br#"{"ping":1}"#).unwrap(), br#"{"ping":1}"#);

        let manifest = |origin: &str| format!(r#"{{"name":"com.example.host","path":"{}","type":"stdio","allowed_origins":["{origin}"]}}"#, host.display());
        std::fs::write(dir.join("com.example.host.json"), manifest("chrome-extension://abc/")).unwrap();
        let dirs = [dir.join("missing"), dir.clone()];
        assert_eq!(find_host_in(&dirs, "com.example.host", "abc").unwrap(), host);
        assert!(find_host_in(&dirs, "com.example.host", "other").unwrap_err().to_string().contains("forbidden"));
        assert!(find_host_in(&dirs, "com.example.none", "abc").unwrap_err().to_string().contains("not found"));
        for bad in ["../etc/passwd", "Com.Example", "a..b", ""] {
            assert!(find_host_in(&dirs, bad, "abc").unwrap_err().to_string().contains("Invalid"), "{bad}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_host_messages_are_refused() {
        let mut framed = ((MAX_FROM_HOST + 1) as u32).to_ne_bytes().to_vec();
        framed.extend([b' '; 8]);
        assert!(read_message(&mut framed.as_slice()).is_err());
        assert_eq!(read_message(&mut [].as_slice()).unwrap(), None);
    }
}
