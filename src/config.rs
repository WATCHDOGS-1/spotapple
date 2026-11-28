use std::env;
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxFallbackMode {
    Auto,
    On,
    Off,
}

impl AxFallbackMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "on" | "1" | "true" | "yes" => Some(Self::On),
            "off" | "0" | "false" | "no" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthCliAction {
    None,
    PrintStatus,
    SetDeveloperTokenStdin,
    SetUserTokenStdin,
    ClearTokens,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub country: String,
    pub drift_tolerance_secs: f64,
    pub cache_path: PathBuf,
    pub temp_pids_path: PathBuf,
    pub profile_dir: PathBuf,
    pub log_path: PathBuf,
    pub verbose: bool,
    pub keep_staged: bool,
    pub headless_probe: bool,
    pub experimental_prefetch: bool,
    pub experimental_ax_fallback: AxFallbackMode,
    pub experimental_api_staging: bool,
    pub experimental_musickit: bool,
    pub prefetch_window: usize,
    pub benchmark: bool,
    pub benchmark_json: bool,
    pub benchmark_live_catalog: bool,
    pub auth_cli_action: AuthCliAction,
}

fn env_bool(key: &str) -> Option<bool> {
    env::var(key).ok().and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    })
}

impl Config {
    pub fn from_args_and_env() -> Result<Self, String> {
        let mut country: Option<String> = None;
        let mut drift_tolerance_secs: f64 = 4.5;
        let mut verbose = false;
        let mut keep_staged = env_bool("SPOTAPPLE_KEEP_STAGED").unwrap_or(false);
        let mut headless_probe = false;

        let mut experimental_prefetch = env_bool("SPOTAPPLE_EXPERIMENTAL_PREFETCH")
            .or_else(|| env_bool("SPOTAPPLE_LEGACY").map(|b| !b))
            .unwrap_or(true);
        let mut experimental_ax_fallback = env::var("SPOTAPPLE_EXPERIMENTAL_AX_FALLBACK")
            .ok()
            .and_then(|v| AxFallbackMode::parse(&v))
            .unwrap_or(AxFallbackMode::Auto);
        let mut experimental_api_staging = env_bool("SPOTAPPLE_API_STAGING").unwrap_or(true);
        let mut experimental_musickit = env_bool("SPOTAPPLE_MUSICKIT_CATALOG").unwrap_or(true);
        let mut prefetch_window = env::var("SPOTAPPLE_PREFETCH_WINDOW")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(15)
            .clamp(1, 15);
        let mut benchmark = false;
        let mut benchmark_json = false;
        let mut benchmark_live_catalog = false;
        let mut auth_cli_action = AuthCliAction::None;

        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-c" | "--country" => {
                    let val = args.next().ok_or("Missing value for --country")?;
                    country = Some(val.trim().to_uppercase());
                }
                "-d" | "--drift" => {
                    let val = args.next().ok_or("Missing value for --drift")?;
                    drift_tolerance_secs = val
                        .parse::<f64>()
                        .map_err(|_| format!("Invalid drift seconds: {val}"))?;
                }
                "-v" | "--verbose" => {
                    verbose = true;
                }
                "--keep-staged" => {
                    keep_staged = true;
                }
                "--headless-probe" => {
                    headless_probe = true;
                }
                "--experimental-prefetch" => {
                    experimental_prefetch = true;
                }
                "--legacy" => {
                    experimental_prefetch = false;
                }
                "--prefetch-window" => {
                    let val = args.next().ok_or("Missing value for --prefetch-window")?;
                    let parsed = val
                        .parse::<usize>()
                        .map_err(|_| format!("Invalid prefetch window: {val}"))?;
                    prefetch_window = parsed.clamp(1, 15);
                }
                "--ax-fallback" => {
                    let val = args.next().ok_or("Missing value for --ax-fallback")?;
                    experimental_ax_fallback = AxFallbackMode::parse(&val).ok_or_else(|| {
                        format!("Invalid --ax-fallback mode '{val}' (expected auto|on|off)")
                    })?;
                }
                "--api-staging" => {
                    experimental_api_staging = true;
                }
                "--no-api-staging" => {
                    experimental_api_staging = false;
                }
                "--musickit-catalog" => {
                    experimental_musickit = true;
                }
                "--no-musickit-catalog" => {
                    experimental_musickit = false;
                }
                "--benchmark" => {
                    benchmark = true;
                }
                "--benchmark-json" => {
                    benchmark = true;
                    benchmark_json = true;
                }
                "--benchmark-live-catalog" => {
                    benchmark = true;
                    benchmark_live_catalog = true;
                }
                "--apple-auth-status" => {
                    auth_cli_action = AuthCliAction::PrintStatus;
                }
                "--set-apple-developer-token-stdin" => {
                    auth_cli_action = AuthCliAction::SetDeveloperTokenStdin;
                }
                "--set-apple-user-token-stdin" => {
                    auth_cli_action = AuthCliAction::SetUserTokenStdin;
                }
                "--clear-apple-tokens" => {
                    auth_cli_action = AuthCliAction::ClearTokens;
                }
                "-h" | "--help" => {
                    println!(
                        "SpotApple - Spotify frontend + Apple Music lossless playback engine\n\n\
                         USAGE:\n  spotapple [OPTIONS]\n\n\
                         OPTIONS:\n  \
                           -c, --country <CODE>          Apple Music 2-letter storefront (auto-detected)\n  \
                           -d, --drift <SECS>            Large-seek resync threshold in seconds (default: 4.5)\n  \
                           --keep-staged                 Keep zzzSpotAppleCache across restarts (zero-AX repeat plays)\n  \
                           --experimental-prefetch       Enable rolling prefetch state machine & zero-AX transitions (default)\n  \
                           --legacy                      Use original sync engine behavior\n  \
                           --prefetch-window <N>         Rolling upcoming track window size 1..15 (default: 15 = 10 after + 5 before)\n  \
                           --ax-fallback <auto|on|off>   Background-only AX staging fallback mode (default: auto)\n  \
                           --api-staging / --no-api-staging  Enable/disable Apple Music REST API staging (when Keychain tokens exist)\n  \
                           --musickit-catalog / --no-musickit-catalog  Enable/disable Swift MusicKit catalog search (requires entitlement)\n  \
                           --benchmark                   Run synthetic & live-IPC latency/focus benchmark suite\n  \
                           --benchmark-json              Run benchmark suite and output JSON\n  \
                           --benchmark-live-catalog      Include synthetic public iTunes/Apple Music HTTP catalog probe in benchmark\n  \
                           --apple-auth-status           Print MusicKit entitlement & Keychain token presence (no secrets)\n  \
                           --set-apple-developer-token-stdin  Read Apple Music developer token from stdin into macOS Keychain\n  \
                           --set-apple-user-token-stdin  Read Apple Music User Token from stdin into macOS Keychain\n  \
                           --clear-apple-tokens          Remove stored Apple Music tokens from macOS Keychain\n  \
                           -v, --verbose                 Verbose logging\n  \
                           -h, --help                    Show this help"
                    );
                    std::process::exit(0);
                }
                // Ignore macOS LaunchServices -psn_* process serial number arg
                other if other.starts_with("-psn_") => {}
                other => return Err(format!("Unknown argument: {other}")),
            }
        }

        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let app_support = home
            .join("Library")
            .join("Application Support")
            .join("SpotApple");
        let cache_dir = home.join("Library").join("Caches").join("SpotApple");
        let log_dir = home.join("Library").join("Logs").join("SpotApple");

        let profile_dir = if headless_probe {
            app_support.join("HeadlessProbeProfile")
        } else {
            app_support.join("SpotifyWebProfile")
        };

        Ok(Self {
            country: country.unwrap_or_else(detect_macos_country),
            drift_tolerance_secs,
            cache_path: cache_dir.join("catalog_cache.json"),
            temp_pids_path: cache_dir.join("temp_playlist_pids.json"),
            profile_dir,
            log_path: log_dir.join("spotapple.log"),
            verbose,
            keep_staged,
            headless_probe,
            experimental_prefetch,
            experimental_ax_fallback,
            experimental_api_staging,
            experimental_musickit,
            prefetch_window,
            benchmark,
            benchmark_json,
            benchmark_live_catalog,
            auth_cli_action,
        })
    }

    #[cfg(test)]
    pub fn for_test(country: &str, experimental_prefetch: bool) -> Self {
        let tmp = env::temp_dir().join("spotapple_unit_test");
        Self {
            country: country.to_string(),
            drift_tolerance_secs: 1.6,
            cache_path: tmp.join("catalog_cache.json"),
            temp_pids_path: tmp.join("temp_playlist_pids.json"),
            profile_dir: tmp.join("Profile"),
            log_path: tmp.join("spotapple.log"),
            verbose: false,
            keep_staged: false,
            headless_probe: false,
            experimental_prefetch,
            experimental_ax_fallback: AxFallbackMode::Auto,
            experimental_api_staging: true,
            experimental_musickit: true,
            prefetch_window: 15,
            benchmark: false,
            benchmark_json: false,
            benchmark_live_catalog: false,
            auth_cli_action: AuthCliAction::None,
        }
    }
}

fn detect_macos_country() -> String {
    if let Ok(output) = Command::new("defaults")
        .args(["read", "-g", "AppleLocale"])
        .output()
    {
        if output.status.success() {
            let s = String::from_utf8_lossy(&output.stdout);
            if let Some((_, region)) = s.trim().rsplit_once('_') {
                let code: String = region.chars().take(2).collect();
                if code.len() == 2 && code.chars().all(|c| c.is_ascii_alphabetic()) {
                    return code.to_uppercase();
                }
            }
        }
    }
    "US".to_string()
}
