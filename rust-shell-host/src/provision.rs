//! Per-boot session provisioning: the token is generated on
//! the machine, at boot, and never baked into the initramfs.
//!
//! `rust-shell-host provision` (a one-shot rust-init service,
//! restart = "Never"):
//! 1. reads 32 bytes from /dev/urandom, hex-encodes them as
//!    the human session token;
//! 2. writes the rust-services config (default
//!    /run/rust-services.toml, mode 0600) holding ONLY the
//!    token's SHA-256 — one identity, the human at the seat,
//!    with the desktop grant set;
//! 3. writes the token itself to the host token file
//!    (default /run/shell-host-token, mode 0600), which the
//!    shell host reads and passes to the runtime on fd 3/4.
//!
//! No agent identity is provisioned at boot: an agent token
//! floating in /run from power-on would be a standing
//! credential nobody asked for. Agents get identities through
//! the approval flow / explicit config, not by default.
//!
//! Idempotent within a boot: if both files already exist, it
//! leaves them (and the running session) alone. A fresh boot
//! has a fresh /run (tmpfs), so tokens rotate every power-on.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::sha256::sha256_hex;

pub const DEFAULT_SERVICES_CONFIG: &str = "/run/rust-services.toml";
pub const DEFAULT_TOKEN_FILE: &str = "/run/shell-host-token";

/// The desktop session grant set for the human principal.
/// `files:read:/` + `files:write:/` because the initramfs
/// root is the whole filesystem today; when a real home
/// exists, narrow these to it (and the host config roots to
/// match). `process:run` is the sharp one — the terminal
/// needs it, and this is the human's own session.
pub const SESSION_GRANTS: &[&str] = &[
    "system:read",
    "files:read:/",
    "files:write:/",
    "process:list",
    "process:run",
    "seat:read",
    "shell:read",
    "shell:act",
    "shell:window",
    "agent:approve",
    "audit:read:all",
];

pub struct ProvisionPaths {
    pub services_config: PathBuf,
    pub token_file: PathBuf,
}

impl Default for ProvisionPaths {
    fn default() -> Self {
        Self {
            services_config: PathBuf::from(DEFAULT_SERVICES_CONFIG),
            token_file: PathBuf::from(DEFAULT_TOKEN_FILE),
        }
    }
}

/// Render the rust-services config for a token hash. Pure, so
/// the exact bytes are testable.
pub fn services_config_toml(token_sha256: &str) -> String {
    let grants = SESSION_GRANTS
        .iter()
        .map(|g| format!("\"{g}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "# Generated at boot by `rust-shell-host provision`.\n\
         # Hash only: the token itself lives in the host token\n\
         # file (0600) and rotates every power-on. Do not bake\n\
         # a copy of this file into an image.\n\
         [[identities]]\n\
         name = \"operator\"\n\
         kind = \"human\"\n\
         token_sha256 = \"{token_sha256}\"\n\
         grants = [{grants}]\n"
    )
}

fn write_0600(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    use std::io::Write;
    file.write_all(contents.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn random_token() -> Result<String, String> {
    let mut buf = [0u8; 32];
    let mut urandom = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("cannot open /dev/urandom: {e}"))?;
    urandom
        .read_exact(&mut buf)
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Provision with an explicit token (tests); returns true when
/// files were written, false when they already existed.
pub fn provision_with_token(paths: &ProvisionPaths, token: &str) -> Result<bool, String> {
    if paths.services_config.exists() && paths.token_file.exists() {
        return Ok(false);
    }
    write_0600(
        &paths.services_config,
        &services_config_toml(&sha256_hex(token.as_bytes())),
    )?;
    write_0600(&paths.token_file, &format!("{token}\n"))?;
    Ok(true)
}

/// The boot entry point. The token is never printed.
pub fn provision(paths: &ProvisionPaths) -> Result<bool, String> {
    if paths.services_config.exists() && paths.token_file.exists() {
        println!("[shell-host] session already provisioned, leaving tokens alone");
        return Ok(false);
    }
    let token = random_token()?;
    provision_with_token(paths, &token)?;
    println!(
        "[shell-host] session provisioned: {} + {} (0600, hash-only config)",
        paths.services_config.display(),
        paths.token_file.display()
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn provision_writes_hash_only_config_and_0600_token() {
        let dir = std::env::temp_dir().join(format!("shell-host-prov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = ProvisionPaths {
            services_config: dir.join("rust-services.toml"),
            token_file: dir.join("shell-host-token"),
        };
        assert!(provision_with_token(&paths, "test").unwrap());
        let config = std::fs::read_to_string(&paths.services_config).unwrap();
        // sha256("test"), the FIPS vector; token itself absent.
        assert!(config.contains("9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"));
        assert!(!config.contains("\"test\""));
        assert!(config.contains("operator"));
        assert!(config.contains("process:run"));
        let token = std::fs::read_to_string(&paths.token_file).unwrap();
        assert_eq!(token.trim(), "test");
        for path in [&paths.services_config, &paths.token_file] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
        // Idempotent: second run leaves files alone.
        assert!(!provision_with_token(&paths, "other").unwrap());
        assert_eq!(
            std::fs::read_to_string(&paths.token_file).unwrap().trim(),
            "test"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
