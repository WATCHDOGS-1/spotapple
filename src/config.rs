use std::env;
use std::path::PathBuf;
use std::process::Command;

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
}

impl Config {
    pub fn from_args_and_env() -> Result<Self, String> {
        let mut country: Option<String> = None;
        let mut drift_tolerance_secs: f64 = 1.6;
        let mut verbose = false;
        let mut keep_staged = env::var("SPOTAPPLE_KEEP_STAGED")
            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);
        let mut headless_probe = false;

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
                "-h" | "--help" => {
                    println!(
                        "SpotApple - Spotify frontend + Apple Music lossless playback engine\n\n\
                         USAGE:\n  spotapple [OPTIONS]\n\n\
                         OPTIONS:\n  \
                           -c, --country <CODE>    Apple Music 2-letter storefront (auto-detected)\n  \
                           -d, --drift <SECS>      Seek/drift resync threshold in seconds (default: 1.6)\n  \
                           --keep-staged           Keep zzzSpotAppleCache across restarts (zero-AX repeat plays)\n  \
                           -v, --verbose           Verbose logging\n  \
                           -h, --help              Show this help"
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
        })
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
