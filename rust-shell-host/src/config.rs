//! Host configuration (TOML). The capability token itself is
//! never in this file and never on argv: config names where the
//! host reads it (`token_env` = environment variable name, or
//! `token_file` = a file only the host can read), and the host
//! passes it to the runtime on fd 3 (`--token-fd 3`).

use std::path::PathBuf;

use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    pub width: u32,
    pub height: u32,
    /// Live runtime protocol socket (runtime connects here).
    pub runtime_socket: PathBuf,
    /// Seat-input socket (NDJSON seat events in).
    pub input_socket: PathBuf,
    /// Timer tick interval forwarded to the runtime.
    pub tick_ms: u64,
    /// `mock` (memory/PPM) or `drm` (dumb-buffer scanout).
    pub scanout: String,
    /// Mock scanout writes each presented frame here as PPM.
    pub ppm_out: Option<PathBuf>,
    /// DRM card path when scanout = "drm" and no fd is passed.
    pub drm_card: Option<PathBuf>,
    /// GPU fd number handed down by rust-init SeatAccess(gpu).
    pub gpu_fd: Option<i32>,
    /// Input fd numbers handed down by rust-init
    /// SeatAccess(input0), SeatAccess(input1), ... in manifest
    /// order. Every fd runs through the same evdev translator
    /// (keyboard/mouse enumeration order does not matter).
    pub input_fds: Vec<i32>,
    /// Input device paths to open directly (bring-up alternative
    /// to input_fds; the seat daemon is the boot path).
    pub input_paths: Vec<PathBuf>,
    /// Spawn (and respawn) the tok-ui runtime in serve mode,
    /// at the scanout's mode size when it has one.
    pub spawn_runtime: bool,
    /// Agent-door socket passed to the runtime
    /// (`--agent-socket`), when set.
    pub agent_socket: Option<PathBuf>,

    // --- legacy one-shot runtime adapter (today's runtime) ---
    pub services_socket: PathBuf,
    pub runtime_bin: Option<PathBuf>,
    pub shell_dir: Option<PathBuf>,
    pub prelude: Option<PathBuf>,
    pub tokui_bin: Option<PathBuf>,
    pub frame_prefix: PathBuf,
    pub clock: Option<String>,
    /// Granted file roots, host-side. Today's runtime takes one
    /// `--root`; the first entry is passed and the rest are held
    /// for the live protocol (see README note for tok-ui chat).
    pub roots: Vec<PathBuf>,
    pub token_env: Option<String>,
    pub token_file: Option<PathBuf>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            width: 960,
            height: 640,
            runtime_socket: PathBuf::from("/run/rust-shell-host-runtime.sock"),
            input_socket: PathBuf::from("/run/rust-shell-host-input.sock"),
            tick_ms: 250,
            scanout: "mock".to_string(),
            ppm_out: None,
            drm_card: None,
            gpu_fd: None,
            input_fds: Vec::new(),
            input_paths: Vec::new(),
            spawn_runtime: false,
            agent_socket: None,
            services_socket: PathBuf::from("/run/rust-services.sock"),
            runtime_bin: None,
            shell_dir: None,
            prelude: None,
            tokui_bin: None,
            frame_prefix: PathBuf::from("/tmp/rust-shell-host-frame"),
            clock: None,
            roots: Vec::new(),
            token_env: None,
            token_file: None,
        }
    }
}

impl HostConfig {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let config: HostConfig =
            toml::from_str(text).map_err(|e| format!("invalid host config: {e}"))?;
        config.validate()?;
        Ok(config)
    }

    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read host config {}: {e}", path.display()))?;
        Self::from_toml(&text)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(16..=1920).contains(&self.width) || !(16..=1200).contains(&self.height) {
            return Err(format!(
                "viewport {}x{} outside tok-ui library caps 16..1920 x 16..1200",
                self.width, self.height
            ));
        }
        if self.tick_ms < 10 {
            return Err("tick_ms must be at least 10".to_string());
        }
        if self.scanout != "mock" && self.scanout != "drm" {
            return Err(format!(
                "scanout must be \"mock\" or \"drm\", got {:?}",
                self.scanout
            ));
        }
        for root in &self.roots {
            if !root.is_absolute() {
                return Err(format!("granted root {} must be absolute", root.display()));
            }
        }
        if self.token_env.is_some() && self.token_file.is_some() {
            return Err("set only one of token_env / token_file".to_string());
        }
        Ok(())
    }

    /// Resolve the capability token from env or file. Never
    /// logged, never placed on argv.
    pub fn resolve_token(&self) -> Result<String, String> {
        if let Some(var) = &self.token_env {
            let token = std::env::var(var)
                .map_err(|_| format!("token environment variable {var} is not set"))?;
            let token = token.trim().to_string();
            if token.is_empty() {
                return Err(format!("token environment variable {var} is empty"));
            }
            return Ok(token);
        }
        if let Some(path) = &self.token_file {
            let token = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read token file {}: {e}", path.display()))?;
            let token = token.trim().to_string();
            if token.is_empty() {
                return Err(format!("token file {} is empty", path.display()));
            }
            return Ok(token);
        }
        Err("no token source configured (token_env or token_file)".to_string())
    }

    /// Validate everything spawning the live runtime needs.
    pub fn validate_spawn(&self) -> Result<(), String> {
        self.validate()?;
        if self.runtime_bin.is_none() {
            return Err("spawn_runtime needs runtime_bin".to_string());
        }
        if self.shell_dir.is_none() {
            return Err("spawn_runtime needs shell_dir".to_string());
        }
        if self.roots.is_empty() {
            return Err("spawn_runtime needs at least one granted root".to_string());
        }
        self.resolve_token()?;
        Ok(())
    }

    /// Validate everything the legacy one-shot adapter needs.
    pub fn validate_legacy(&self) -> Result<(), String> {
        self.validate()?;
        if self.runtime_bin.is_none() {
            return Err("legacy mode needs runtime_bin".to_string());
        }
        if self.shell_dir.is_none() {
            return Err("legacy mode needs shell_dir".to_string());
        }
        if self.roots.is_empty() {
            return Err("legacy mode needs at least one granted root".to_string());
        }
        self.resolve_token()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_validation() {
        let config = HostConfig::from_toml("").unwrap();
        assert_eq!((config.width, config.height), (960, 640));
        assert_eq!(config.tick_ms, 250);
        assert!(HostConfig::from_toml("width = 4000\n").is_err());
        assert!(HostConfig::from_toml("scanout = \"vulkan\"\n").is_err());
        assert!(HostConfig::from_toml("roots = [\"relative\"]\n").is_err());
        assert!(HostConfig::from_toml("token_env = \"X\"\ntoken_file = \"/tmp/t\"\n").is_err());
    }

    #[test]
    fn token_from_file_trimmed() {
        let dir = std::env::temp_dir().join(format!("shell-host-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        std::fs::write(&path, "  secret-token\n").unwrap();
        let config =
            HostConfig::from_toml(&format!("token_file = {:?}\n", path.to_string_lossy())).unwrap();
        assert_eq!(config.resolve_token().unwrap(), "secret-token");
    }
}
