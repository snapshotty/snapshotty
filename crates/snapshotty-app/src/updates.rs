//! "Check for updates": asks GitHub for the newest release at most once a day, and only when the
//! user turned it on. Nothing identifying is sent beyond a generic client name.

use crate::state::{AppAction, AppContext};
use snapshotty_config::UpdateChannel;
use std::sync::Arc;
use std::time::Duration;

const RELEASES_URL: &str = "https://api.github.com/repos/snapshotty/snapshotty/releases";
const CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;

/// A release newer than the running app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub version: String,
    pub url: String,
    pub prerelease: bool,
}

/// `1.2.0`, `v1.2.0` or `1.2.0-beta.1` as comparable numbers; a pre-release sorts below its release.
fn version_key(v: &str) -> (Vec<u64>, bool) {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match v.split_once('-') {
        Some((core, _)) => (core, true),
        None => (v, false),
    };
    let nums = core
        .split('.')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect();
    (nums, pre)
}

/// Whether `candidate` is a newer version than `current`.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let (mut a, a_pre) = version_key(candidate);
    let (mut b, b_pre) = version_key(current);
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    match a.cmp(&b) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        // Same numbers: 1.2.0 is newer than 1.2.0-beta, never the other way round.
        std::cmp::Ordering::Equal => b_pre && !a_pre,
    }
}

/// The newest release newer than `current` in a GitHub `releases` response. Drafts are ignored,
/// and pre-releases count only on the beta channel.
pub fn newest_update(
    releases_json: &str,
    current: &str,
    channel: UpdateChannel,
) -> Option<AvailableUpdate> {
    let releases: Vec<serde_json::Value> = serde_json::from_str(releases_json).ok()?;
    releases
        .iter()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false))
        .filter(|r| channel == UpdateChannel::Beta || !r["prerelease"].as_bool().unwrap_or(false))
        .filter_map(|r| {
            let version = r["tag_name"]
                .as_str()?
                .trim_start_matches(['v', 'V'])
                .to_string();
            let url = r["html_url"].as_str()?.to_string();
            // Only ever open a web link we were given by GitHub.
            url.starts_with("https://github.com/")
                .then_some(AvailableUpdate {
                    version,
                    url,
                    prerelease: r["prerelease"].as_bool().unwrap_or(false),
                })
        })
        .filter(|u| is_newer(&u.version, current))
        .max_by(|a, b| {
            if is_newer(&a.version, &b.version) {
                std::cmp::Ordering::Greater
            } else if is_newer(&b.version, &a.version) {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
}

/// Asks GitHub. Blocking: call from a worker thread.
pub fn fetch_update(
    current: &str,
    channel: UpdateChannel,
) -> Result<Option<AvailableUpdate>, String> {
    let agent = snapshotty_core::http::agent_builder()
        .timeout(Duration::from_secs(15))
        .user_agent("snapshotty-update-check")
        .build();
    let body = agent
        .get(RELEASES_URL)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())?;
    Ok(newest_update(&body, current, channel))
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Runs the daily check if the user enabled it and a day passed since the last one. Call at
/// startup from a worker thread. Tells the user once per new version.
pub fn check_if_due(ctx: &Arc<AppContext>) {
    let prefs = ctx.prefs().updates;
    if !prefs.check_for_updates || now_unix() - prefs.last_checked_unix < CHECK_INTERVAL_SECS {
        return;
    }
    let current = env!("CARGO_PKG_VERSION");
    let result = fetch_update(current, prefs.channel);
    ctx.update_preferences(|p| p.updates.last_checked_unix = now_unix());
    match result {
        Ok(Some(update)) if update.version != prefs.last_notified_version => {
            let version = update.version.clone();
            ctx.update_preferences(|p| p.updates.last_notified_version = version);
            ctx.dispatch(AppAction::ShowToast {
                title: format!("Snapshotty {} is available", update.version),
                body: Some(format!("You have {current}. {}", update.url)),
                is_error: false,
            });
        }
        Ok(_) => {}
        Err(err) => tracing::debug!("update check failed: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_and_prereleases_sort_below_their_release() {
        assert!(is_newer("1.10.0", "1.9.9"));
        assert!(is_newer("v2.0", "1.9.9"));
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("1.0.0", "1.0.1"));
        assert!(is_newer("1.1.0", "1.1.0-beta.2"));
        assert!(!is_newer("1.1.0-beta.2", "1.1.0"));
        assert!(is_newer("1.1.0-beta.1", "1.0.9"));
    }

    fn release(tag: &str, pre: bool, draft: bool) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "prerelease": pre,
            "draft": draft,
            "html_url": format!("https://github.com/snapshotty/snapshotty/releases/tag/{tag}"),
        })
    }

    #[test]
    fn stable_ignores_prereleases_and_drafts_and_picks_the_newest() {
        let json = serde_json::json!([
            release("v1.4.0-beta.1", true, false),
            release("v1.3.0", false, false),
            release("v1.9.0", false, true),
            release("v1.2.0", false, false),
        ])
        .to_string();
        let stable = newest_update(&json, "1.2.0", UpdateChannel::Stable).unwrap();
        assert_eq!(stable.version, "1.3.0");
        let beta = newest_update(&json, "1.2.0", UpdateChannel::Beta).unwrap();
        assert_eq!(beta.version, "1.4.0-beta.1");
        assert!(beta.prerelease);
        assert_eq!(newest_update(&json, "1.3.0", UpdateChannel::Stable), None);
    }

    #[test]
    fn only_github_links_are_accepted_and_bad_json_is_no_update() {
        let evil = serde_json::json!([{
            "tag_name": "v9.0.0", "prerelease": false, "draft": false,
            "html_url": "https://evil.example/download"
        }])
        .to_string();
        assert_eq!(newest_update(&evil, "1.0.0", UpdateChannel::Stable), None);
        assert_eq!(
            newest_update("not json", "1.0.0", UpdateChannel::Stable),
            None
        );
    }
}
