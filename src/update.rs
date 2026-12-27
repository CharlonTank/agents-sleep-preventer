//! `asp update`: the menu bar app's update from the command line, for when
//! its icon is hidden or another app drives ASP. The app itself installs it,
//! through Sparkle (signature checks included) and without a window: the
//! command leaves a request file that the app reads within 2 s, and the app
//! writes back the reason when it fails.

use crate::settings::AppSettings;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const REQUEST: &str = "update-request";
const FAILURE: &str = "update-failure";
const FEED_TIMEOUT: Duration = Duration::from_secs(20);
/// The app reads the request every 2 s.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub fn cmd_update(check: bool) -> Result<()> {
    let binary = std::env::current_exe()?.canonicalize()?;
    let app = bundle_of(&binary).context("asp does not run from an installed app")?;
    let installed = plist_value(app, "CFBundleShortVersionString")?;
    let latest = latest_version(&plist_value(app, "SUFeedURL")?)?;
    let available = is_newer(&latest, &installed).then_some(latest);

    if check {
        println!("{}", serde_json::json!({ "installed": installed, "available": available }));
        return Ok(());
    }
    match available {
        Some(version) => {
            install(app, &version)?;
            println!("Agent Session Pilot {version} is installed and running");
        }
        None => println!("Agent Session Pilot {installed} is up to date"),
    }
    Ok(())
}

/// `X.app` for `X.app/Contents/MacOS/asp`.
fn bundle_of(binary: &Path) -> Option<&Path> {
    let app = binary.ancestors().nth(3)?;
    (app.extension()? == "app").then_some(app)
}

fn plist_value(app: &Path, key: &str) -> Result<String> {
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(app.join("Contents/Info.plist"))
        .output()?;
    if !output.status.success() {
        bail!("No {key} in {}", app.display());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn latest_version(feed: &str) -> Result<String> {
    let config = ureq::Agent::config_builder().timeout_global(Some(FEED_TIMEOUT)).build();
    let appcast = ureq::Agent::new_with_config(config)
        .get(feed)
        .call()
        .and_then(|response| response.into_body().read_to_string())
        .context("Could not read the update feed")?;
    newest_in(&appcast).context("No version in the update feed")
}

fn newest_in(appcast: &str) -> Option<String> {
    let version = regex::Regex::new(r"<sparkle:shortVersionString>\s*([0-9.]+)\s*<").ok()?;
    version
        .captures_iter(appcast)
        .map(|found| found[1].to_string())
        .max_by_key(|found| numbers(found))
}

fn numbers(version: &str) -> Vec<u32> {
    version.split('.').map(|part| part.parse().unwrap_or(0)).collect()
}

fn is_newer(version: &str, than: &str) -> bool {
    numbers(version) > numbers(than)
}

/// The running menu bar app of this bundle.
fn running_app(app: &Path) -> Option<u32> {
    let binary = app.join("Contents/MacOS/AgentsSleepPreventer");
    crate::load_process_table()
        .into_iter()
        .find(|process| Path::new(&process.arg0) == binary)
        .map(|process| process.pid)
}

fn install(app: &Path, version: &str) -> Result<()> {
    let before = running_app(app).context("Agent Session Pilot is not running: open it first")?;
    let data_dir = AppSettings::settings_path()
        .parent()
        .map(PathBuf::from)
        .context("No data folder")?;
    let request = data_dir.join(REQUEST);
    let failure = data_dir.join(FAILURE);
    fs::create_dir_all(&data_dir)?;
    let _ = fs::remove_file(&failure);
    fs::write(&request, version)?;

    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        if let Ok(reason) = fs::read_to_string(&failure) {
            let _ = fs::remove_file(&failure);
            bail!("{}", reason.trim());
        }
        if started.elapsed() > ANSWER_TIMEOUT && request.exists() {
            let _ = fs::remove_file(&request);
            bail!("Agent Session Pilot did not answer");
        }
        // Mid-replacement the bundle has no Info.plist: not there yet.
        let replaced = plist_value(app, "CFBundleShortVersionString")
            .is_ok_and(|installed| !is_newer(version, &installed));
        if replaced && running_app(app).is_some_and(|pid| pid != before) {
            return Ok(());
        }
        if started.elapsed() > INSTALL_TIMEOUT {
            bail!("{version} is still not running after {} min", INSTALL_TIMEOUT.as_secs() / 60);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_version_of_the_feed_is_offered_only_when_newer() {
        let feed = "<item><sparkle:shortVersionString>5.8.9</sparkle:shortVersionString></item>\
            <item><sparkle:shortVersionString>5.8.19</sparkle:shortVersionString></item>\
            <item><sparkle:shortVersionString>5.7.30</sparkle:shortVersionString></item>";
        assert_eq!(newest_in(feed).as_deref(), Some("5.8.19"));
        assert_eq!(newest_in("<html>502 Bad Gateway</html>"), None);
        assert!(is_newer("5.8.19", "5.8.9"));
        assert!(is_newer("5.9.0", "5.8.19"));
        assert!(!is_newer("5.8.19", "5.8.19"));
        assert!(!is_newer("5.8.18", "5.8.19"));
    }

    #[test]
    fn the_app_is_found_from_its_binary_only() {
        assert_eq!(
            bundle_of(Path::new("/Applications/AgentsSleepPreventer.app/Contents/MacOS/asp")),
            Some(Path::new("/Applications/AgentsSleepPreventer.app"))
        );
        assert_eq!(bundle_of(Path::new("/tmp/project/target/debug/asp")), None);
        assert_eq!(bundle_of(Path::new("/asp")), None);
    }

    #[test]
    fn plist_values_are_read_and_a_missing_one_is_an_error() {
        let app = tempfile::tempdir().unwrap();
        fs::create_dir(app.path().join("Contents")).unwrap();
        fs::copy("Info.plist", app.path().join("Contents/Info.plist")).unwrap();
        assert_eq!(
            plist_value(app.path(), "CFBundleShortVersionString").unwrap(),
            env!("CARGO_PKG_VERSION")
        );
        assert!(plist_value(app.path(), "SUFeedURL").unwrap().ends_with("/appcast.xml"));
        assert!(plist_value(app.path(), "Nothing").is_err());
    }
}
