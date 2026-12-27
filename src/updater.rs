use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui;
use serde::Deserialize;

/// GitHub `owner/repo` slug detected from the WaweFX origin repository (`KNCsCreations/WaweFX`).
pub const GITHUB_REPO_SLUG: &str = "KNCsCreations/WaweFX";

/// GitHub REST API endpoint queried once in the background at startup.
pub const GITHUB_LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/KNCsCreations/WaweFX/releases/latest";

/// Compiled crate version (`Cargo.toml`).
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const UPDATER_USER_AGENT: &str = "WaweFX-Updater";

/// Details about a newer GitHub Release discovered in the background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
    pub release_notes: String,
}

/// Live state of the non-blocking GitHub Release check shown in Settings and Toolbar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateCheckState {
    #[default]
    Checking,
    UpToDate,
    UpdateAvailable(UpdateInfo),
    OfflineOrUnavailable,
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseResponse {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Thread-safe handle to the background GitHub Release update checker.
#[derive(Clone)]
pub struct UpdateChecker {
    latest: Arc<Mutex<Option<UpdateInfo>>>,
    state: Arc<Mutex<UpdateCheckState>>,
}

impl UpdateChecker {
    /// Spawns a detached background thread that checks GitHub Releases once with a 5s timeout.
    pub fn spawn(ctx: egui::Context) -> Self {
        let latest = Arc::new(Mutex::new(None));
        let state = Arc::new(Mutex::new(UpdateCheckState::Checking));

        let latest_bg = Arc::clone(&latest);
        let state_bg = Arc::clone(&state);

        let spawn_res = thread::Builder::new()
            .name("wawefx-update-checker".to_string())
            .spawn(move || {
                match fetch_latest_release() {
                    Ok(Some(info)) => {
                        if let Ok(mut guard) = latest_bg.lock() {
                            *guard = Some(info.clone());
                        }
                        if let Ok(mut st) = state_bg.lock() {
                            *st = UpdateCheckState::UpdateAvailable(info);
                        }
                    }
                    Ok(None) => {
                        if let Ok(mut st) = state_bg.lock() {
                            *st = UpdateCheckState::UpToDate;
                        }
                    }
                    Err(()) => {
                        // Fail silently when offline, rate-limited, or blocked.
                        if let Ok(mut st) = state_bg.lock() {
                            *st = UpdateCheckState::OfflineOrUnavailable;
                        }
                    }
                }
                ctx.request_repaint();
            });

        if spawn_res.is_err()
            && let Ok(mut st) = state.lock()
        {
            *st = UpdateCheckState::OfflineOrUnavailable;
        }

        Self { latest, state }
    }

    /// Returns `Some(UpdateInfo)` if a strictly newer GitHub Release is available.
    pub fn available_update(&self) -> Option<UpdateInfo> {
        self.latest.lock().ok().and_then(|g| g.clone())
    }

    /// Returns the current update checker state for display in Settings.
    pub fn check_state(&self) -> UpdateCheckState {
        self.state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(UpdateCheckState::OfflineOrUnavailable)
    }
}

fn fetch_latest_release() -> Result<Option<UpdateInfo>, ()> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let response = agent
        .get(GITHUB_LATEST_RELEASE_API_URL)
        .set("User-Agent", UPDATER_USER_AGENT)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|_| ())?;

    if response.status() != 200 {
        return Err(());
    }

    let body = response.into_string().map_err(|_| ())?;
    evaluate_release_json(CURRENT_VERSION, &body)
}

/// Validates that a release URL uses `http://` or `https://` with a non-empty host and contains
/// no whitespace, control characters, or shell-unsafe delimiters.
pub fn is_valid_release_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        return false;
    }
    !trimmed.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '"' | '\'' | '<' | '>' | '\\' | '`' | '|' | '^' | ';')
    })
}

/// Parses a GitHub Releases JSON payload and returns `Some(UpdateInfo)` when `tag_name` is
/// strictly newer than `current_version`.
pub fn evaluate_release_json(current_version: &str, body: &str) -> Result<Option<UpdateInfo>, ()> {
    let parsed: GitHubReleaseResponse = serde_json::from_str(body).map_err(|_| ())?;
    if parsed.draft || parsed.prerelease {
        return Ok(None);
    }
    let trimmed_url = parsed.html_url.trim();
    if !is_valid_release_url(trimmed_url) {
        return Err(());
    }

    if !is_version_newer(current_version, &parsed.tag_name) {
        return Ok(None);
    }

    let clean_ver = parsed
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();

    Ok(Some(UpdateInfo {
        version: clean_ver,
        url: trimmed_url.to_string(),
        release_notes: parsed.body.unwrap_or_default(),
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSemver {
    triplet: (u64, u64, u64),
    prerelease: Option<String>,
}

fn parse_semver(raw: &str) -> Option<ParsedSemver> {
    let stripped = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = stripped.split('+').next()?.trim();
    if without_build.is_empty() {
        return None;
    }
    let (core, prerelease) = match without_build.split_once('-') {
        Some((c, pre)) => {
            let pre_trimmed = pre.trim();
            if pre_trimmed.is_empty() {
                return None;
            }
            (c.trim(), Some(pre_trimmed.to_string()))
        }
        None => (without_build, None),
    };
    if core.is_empty() {
        return None;
    }

    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts
        .next()
        .map(str::parse::<u64>)
        .transpose()
        .ok()?
        .unwrap_or(0);
    let patch = parts
        .next()
        .map(str::parse::<u64>)
        .transpose()
        .ok()?
        .unwrap_or(0);
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedSemver {
        triplet: (major, minor, patch),
        prerelease,
    })
}

fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ap), Some(bp)) => {
                let ord = match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                    (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                    (Err(_), Err(_)) => ap.cmp(bp),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Parses `"v1.2.3"` / `"1.2.3-beta"` into `(major, minor, patch)`.
pub fn parse_semver_triplet(raw: &str) -> Option<(u64, u64, u64)> {
    parse_semver(raw).map(|v| v.triplet)
}

/// Returns `true` strictly when `remote_tag` represents a higher SemVer 2.0.0 version
/// than `current`.
pub fn is_version_newer(current: &str, remote_tag: &str) -> bool {
    let (Some(cur), Some(rem)) = (parse_semver(current), parse_semver(remote_tag)) else {
        return false;
    };
    match rem.triplet.cmp(&cur.triplet) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (cur.prerelease.as_deref(), rem.prerelease.as_deref()) {
            (Some(_), None) => true,
            (None, Some(_)) | (None, None) => false,
            (Some(cur_pre), Some(rem_pre)) => {
                compare_prerelease(rem_pre, cur_pre) == std::cmp::Ordering::Greater
            }
        },
    }
}

/// Opens a GitHub Release URL in the user's default browser without blocking the UI thread.
pub fn open_release_url(url: &str) {
    let trimmed = url.trim();
    if !is_valid_release_url(trimmed) {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Invoke url.dll directly rather than `cmd /C start` so shell metacharacters like `&`
        // in query strings are never interpreted by cmd.exe.
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(trimmed).spawn();
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(trimmed).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::{evaluate_release_json, is_version_newer, parse_semver_triplet};

    #[test]
    fn parses_and_compares_semver_versions() {
        assert_eq!(parse_semver_triplet("0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse_semver_triplet("v1.2.10"), Some((1, 2, 10)));
        assert_eq!(parse_semver_triplet("V2.0"), Some((2, 0, 0)));
        assert_eq!(parse_semver_triplet("v1.3.0-rc.1"), Some((1, 3, 0)));
        assert_eq!(parse_semver_triplet("invalid"), None);

        assert!(is_version_newer("0.1.0", "v0.1.1"));
        assert!(is_version_newer("0.1.0", "v1.0.0"));
        assert!(is_version_newer("1.2.3", "1.10.0"));
        assert!(!is_version_newer("0.1.0", "v0.1.0"));
        assert!(!is_version_newer("1.2.0", "v1.1.9"));
    }

    #[test]
    fn evaluates_github_release_json_payloads() {
        let newer_json = r#"{
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/KNCsCreations/WaweFX/releases/tag/v0.2.0",
            "body": "Bug fixes and performance improvements."
        }"#;
        let info = evaluate_release_json("0.1.0", newer_json)
            .expect("valid json")
            .expect("0.2.0 > 0.1.0");
        assert_eq!(info.version, "0.2.0");
        assert_eq!(
            info.url,
            "https://github.com/KNCsCreations/WaweFX/releases/tag/v0.2.0"
        );
        assert_eq!(info.release_notes, "Bug fixes and performance improvements.");

        assert_eq!(evaluate_release_json("0.2.0", newer_json), Ok(None));
        assert_eq!(evaluate_release_json("0.3.0", newer_json), Ok(None));
        assert!(evaluate_release_json("0.1.0", "not json").is_err());
    }

    #[test]
    fn evaluates_null_body_drafts_prereleases_and_validates_urls() {
        let null_body_json = r#"{
            "tag_name": "v1.1.0",
            "html_url": "https://github.com/KNCsCreations/WaweFX/releases/tag/v1.1.0?ref=app&src=updater",
            "body": null
        }"#;
        let info = evaluate_release_json("1.0.5", null_body_json)
            .expect("null body should parse")
            .expect("1.1.0 > 1.0.5");
        assert_eq!(info.version, "1.1.0");
        assert_eq!(info.release_notes, "");

        let draft_json = r#"{
            "tag_name": "v2.0.0",
            "html_url": "https://github.com/KNCsCreations/WaweFX/releases/tag/v2.0.0",
            "draft": true
        }"#;
        assert_eq!(evaluate_release_json("1.0.5", draft_json), Ok(None));

        let pre_json = r#"{
            "tag_name": "v2.0.0-rc.1",
            "html_url": "https://github.com/KNCsCreations/WaweFX/releases/tag/v2.0.0-rc.1",
            "prerelease": true
        }"#;
        assert_eq!(evaluate_release_json("1.0.5", pre_json), Ok(None));

        // Shell-unsafe or malformed URLs must be rejected.
        for bad in [
            "javascript:alert(1)",
            "https://",
            "https://github.com/a b",
            "https://github.com/a|calc",
            "https://github.com/a\"calc",
            "https://github.com/a>out",
        ] {
            assert!(!super::is_valid_release_url(bad), "expected reject: {bad}");
        }
        assert!(super::is_valid_release_url(
            "https://github.com/KNCsCreations/WaweFX/releases/tag/v1.1.0?a=1&b=2"
        ));
    }

    #[test]
    fn compares_semver_prereleases_and_build_metadata() {
        assert!(is_version_newer("1.0.5-rc.1", "v1.0.5"));
        assert!(!is_version_newer("1.0.5", "v1.0.5-rc.1"));
        assert!(is_version_newer("1.0.5-beta.2", "v1.0.5-beta.10"));
        assert!(is_version_newer("1.0.5-alpha.1", "v1.0.5-beta.1"));
        assert!(!is_version_newer("1.0.5+build.1", "v1.0.5+build.2"));
    }
}
