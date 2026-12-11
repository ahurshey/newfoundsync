// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Alex Hurshman and the Newfoundsync contributors.

//! Self-signed TLS for the web server.
//!
//! Browsers only expose WebCodecs (and Wake Lock, etc.) in a *secure context* —
//! HTTPS or `localhost`. A plain `http://192.168.x.x` LAN URL is "insecure", so the
//! decoder is hidden and nothing plays on phones / other PCs. There's no public CA
//! that will certify a private LAN IP, so we mint our own self-signed certificate
//! (persisted, with the LAN IP + hostname in the SAN). The user accepts a one-time
//! "not private — proceed" prompt per device; after that the page is a secure
//! context and WebCodecs works.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use newfoundsync_core::net;

/// Where the persisted cert/key live (stable across restarts → accept once/device).
///
/// `None` when there is no per-user data directory. The shared temp directory is deliberately NOT a
/// fallback: another local user could create `Newfoundsync/` there first and plant a key of their
/// choosing, or read ours.
fn cert_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join("Newfoundsync"))
}

/// Load the persisted cert/key (PEM), or generate + persist a fresh self-signed
/// pair. Returns `(cert_pem, key_pem)`.
pub fn load_or_create_cert() -> Result<(Vec<u8>, Vec<u8>)> {
    let Some(dir) = cert_dir() else {
        tracing::warn!(
            "no per-user data directory (LOCALAPPDATA / XDG_DATA_HOME / HOME); using a certificate \
             for this run only, so every device will be asked to accept it again next time"
        );
        return generate();
    };
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");

    if let (Ok(cert), Ok(key)) = (fs::read(&cert_path), fs::read(&key_path)) {
        if pair_is_usable(&cert, &key) {
            restrict_permissions(&key_path); // key files written by older versions were 0644
            return Ok((cert, key));
        }
        // A crash between writing the two files, a truncated write, or a hand-edited file. Serving
        // it would fail on every launch, so replace the pair (devices accept the new one once).
        tracing::warn!(dir = %dir.display(), "the saved TLS certificate and key do not form a usable pair; making a new one");
    }

    let (cert_pem, key_pem) = generate()?;
    // Best-effort persist; if the dir isn't writable we still serve this session.
    if let Err(e) = fs::create_dir_all(&dir)
        .and_then(|()| write_atomic(&key_path, &key_pem, true))
        .and_then(|()| write_atomic(&cert_path, &cert_pem, false))
    {
        tracing::warn!(dir = %dir.display(), "could not save the TLS certificate ({e}); devices will be asked to accept a new one next run");
    }
    Ok((cert_pem, key_pem))
}

/// Mint a fresh self-signed certificate and key.
fn generate() -> Result<(Vec<u8>, Vec<u8>)> {
    // Subject Alternative Names: the LAN IP + hostname + localhost. (For a
    // self-signed cert the SAN doesn't remove the warning, but it's correct.)
    let mut sans: Vec<String> = vec!["localhost".into(), "127.0.0.1".into()];
    if let Some(ip) = net::primary_lan_ipv4() {
        sans.push(ip.to_string());
    }
    if let Ok(host) = std::env::var("COMPUTERNAME") {
        if !host.is_empty() {
            sans.push(host.clone());
            sans.push(format!("{host}.local"));
        }
    }

    let certified =
        rcgen::generate_simple_self_signed(sans).context("generate self-signed certificate")?;
    let cert_pem = certified.cert.pem().into_bytes();
    let key_pem = certified.signing_key.serialize_pem().into_bytes();
    Ok((cert_pem, key_pem))
}

/// Whether `cert_pem` and `key_pem` parse and belong together — i.e. the server can start with them.
fn pair_is_usable(cert_pem: &[u8], key_pem: &[u8]) -> bool {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    let Ok(cert) = CertificateDer::from_pem_slice(cert_pem) else { return false };
    let Ok(key) = PrivateKeyDer::from_pem_slice(key_pem) else { return false };
    let Ok(signer) = rustls::crypto::ring::sign::any_supported_type(&key) else { return false };
    rustls::sign::CertifiedKey::new(vec![cert], signer).keys_match().is_ok()
}

/// Write `bytes` to `path` via a sibling temp file + rename, so a crash never leaves a truncated
/// file. With `private`, the file is created owner-only (0600) on Unix before any byte is written.
fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private; // per-user %LOCALAPPDATA% is already private to the user on Windows
    let result = opts.open(&tmp).and_then(|mut f| {
        f.write_all(bytes)?;
        f.sync_all()
    });
    match result.and_then(|()| fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Make an existing key file owner-only (Unix). Best-effort.
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            if meta.permissions().mode() & 0o077 != 0 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_pair_is_usable_and_mismatched_pairs_are_not() {
        let (cert_a, key_a) = generate().unwrap();
        let (cert_b, key_b) = generate().unwrap();
        assert!(pair_is_usable(&cert_a, &key_a));
        assert!(pair_is_usable(&cert_b, &key_b));
        assert!(!pair_is_usable(&cert_a, &key_b), "new key next to the old cert");
        assert!(!pair_is_usable(&cert_a[..cert_a.len() / 2], &key_a), "truncated cert");
        assert!(!pair_is_usable(&cert_a, b""), "empty key");
    }

    #[cfg(unix)]
    #[test]
    fn the_key_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nfs-tls-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key.pem");
        write_atomic(&key, b"secret", true).unwrap();
        assert_eq!(fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&key).unwrap(), b"secret");
        // An old world-readable key gets tightened.
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        restrict_permissions(&key);
        assert_eq!(fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }
}
