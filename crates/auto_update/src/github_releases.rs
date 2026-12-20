use anyhow::{Context as _, Result};
use http_client::{
    AsyncBody, HttpClient as _, HttpClientWithUrl, HttpRequestExt as _, RedirectPolicy,
};
use release_channel::ReleaseChannel;
use semver::{BuildMetadata, Prerelease, Version};
use serde::Deserialize;
use settings::{RegisterSetting, Settings};
use smol::io::AsyncReadExt as _;

use crate::ReleaseAsset;

const DEFAULT_REPOSITORY: &str = "AaronAmelink/zed";
const REMOTE_SERVER_ASSET: &str = "zed-remote-server-linux-x86_64.gz";

/// The GitHub repository whose rolling `latest-*` releases the dev channel
/// updates from, as `owner/name`.
#[derive(Clone, Debug, RegisterSetting)]
pub struct AutoUpdateRepository(pub String);

impl Settings for AutoUpdateRepository {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(
            content
                .auto_update_repository
                .clone()
                .unwrap_or_else(|| DEFAULT_REPOSITORY.to_string()),
        )
    }
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    target_commitish: String,
    body: Option<String>,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    state: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct ForkRelease {
    pub commit_sha: String,
    pub installer_url: String,
}

fn release_tag(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("latest-macos"),
        ("windows", "x86_64") => Some("latest-windows"),
        _ => None,
    }
}

fn installer_asset_name(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("Zed-aarch64.dmg"),
        ("windows", "x86_64") => Some("Zed-x86_64.exe"),
        _ => None,
    }
}

/// Whether the fork's GitHub releases are the update source for this build.
pub fn uses_fork_releases(channel: ReleaseChannel, os: &str, arch: &str) -> bool {
    channel == ReleaseChannel::Dev && release_tag(os, arch).is_some()
}

pub fn polls_for_updates(channel: ReleaseChannel, os: &str, arch: &str) -> bool {
    channel.poll_for_updates() || uses_fork_releases(channel, os, arch)
}

pub fn release_page_url(repository: &str, os: &str, arch: &str) -> String {
    match release_tag(os, arch) {
        Some(tag) => format!("https://github.com/{repository}/releases/tag/{tag}"),
        None => format!("https://github.com/{repository}/commits/main/"),
    }
}

fn is_full_sha(candidate: &str) -> bool {
    candidate.len() == 40
        && candidate
            .chars()
            .all(|character| character.is_ascii_hexdigit())
}

fn release_commit_sha(release: &GithubRelease) -> Option<String> {
    let from_body = release.body.as_deref().and_then(|body| {
        body.lines().find_map(|line| {
            let candidate = line.trim().strip_prefix("sha:")?.trim();
            is_full_sha(candidate).then(|| candidate.to_ascii_lowercase())
        })
    });
    from_body.or_else(|| {
        is_full_sha(&release.target_commitish)
            .then(|| release.target_commitish.to_ascii_lowercase())
    })
}

/// Returns `None` when the release is still being uploaded or lacks a commit SHA.
fn parse_release(json: &[u8], os: &str, arch: &str) -> Result<Option<ForkRelease>> {
    let release: GithubRelease =
        serde_json::from_slice(json).context("error deserializing GitHub release")?;
    let installer_name = installer_asset_name(os, arch)
        .with_context(|| format!("no fork release for {os} {arch}"))?;

    let is_uploaded = |name: &str| {
        release.assets.iter().find(|asset| {
            asset.name == name
                && asset
                    .state
                    .as_deref()
                    .is_none_or(|state| state == "uploaded")
        })
    };
    let Some(installer) = is_uploaded(installer_name) else {
        return Ok(None);
    };
    if is_uploaded(REMOTE_SERVER_ASSET).is_none() {
        return Ok(None);
    }
    let Some(commit_sha) = release_commit_sha(&release) else {
        return Ok(None);
    };

    Ok(Some(ForkRelease {
        commit_sha,
        installer_url: installer.browser_download_url.clone(),
    }))
}

fn same_commit(first: &str, second: &str) -> bool {
    let first = first.to_ascii_lowercase();
    let second = second.to_ascii_lowercase();
    !first.is_empty()
        && !second.is_empty()
        && (first.starts_with(&second) || second.starts_with(&first))
}

/// `already_installed_build` is the build metadata of an update installed
/// during this session, which takes precedence over the running binary.
fn is_newer(running_sha: &str, already_installed_build: Option<&str>, release_sha: &str) -> bool {
    let current = already_installed_build.unwrap_or(running_sha);
    !same_commit(current, release_sha)
}

fn fork_version(installed_version: &Version, commit_sha: &str) -> Result<Version> {
    let mut version = installed_version.clone();
    version.pre = Prerelease::EMPTY;
    let short_sha: String = commit_sha.chars().take(7).collect();
    version.build = BuildMetadata::new(&short_sha)?;
    Ok(version)
}

fn validate_repository(repository: &str) -> Result<()> {
    let is_valid_part = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
    };
    let mut parts = repository.split('/');
    let valid = matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(name), None) if is_valid_part(owner) && is_valid_part(name)
    );
    anyhow::ensure!(
        valid,
        "invalid auto_update_repository {repository:?}, expected owner/name"
    );
    Ok(())
}

/// Returns the release to install, or `None` when the running build is current.
pub async fn find_update(
    client: &HttpClientWithUrl,
    repository: &str,
    os: &str,
    arch: &str,
    running_sha: Option<&str>,
    installed_version: &Version,
    already_updated: Option<&Version>,
) -> Result<Option<(ReleaseAsset, Version)>> {
    let Some(running_sha) = running_sha else {
        anyhow::bail!("this build has no commit SHA, so it cannot tell whether a release is newer");
    };
    validate_repository(repository)?;
    let tag = release_tag(os, arch).with_context(|| format!("no fork release for {os} {arch}"))?;

    let request = http_client::Request::builder()
        .uri(format!(
            "https://api.github.com/repos/{repository}/releases/tags/{tag}"
        ))
        .header("User-Agent", "zed-fork-auto-update")
        .header("Accept", "application/vnd.github+json")
        .follow_redirects(RedirectPolicy::FollowAll)
        .body(AsyncBody::default())?;
    let mut response = client.send(request).await?;
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "failed to fetch GitHub release {repository} {tag}: {} {}",
        response.status(),
        String::from_utf8_lossy(&body),
    );

    let Some(release) = parse_release(&body, os, arch)? else {
        log::info!("auto-update: release {tag} is incomplete, skipping");
        return Ok(None);
    };
    let already_installed_build = already_updated.map(|version| version.build.as_str());
    if !is_newer(running_sha, already_installed_build, &release.commit_sha) {
        return Ok(None);
    }

    let version = fork_version(installed_version, &release.commit_sha)?;
    Ok(Some((
        ReleaseAsset {
            version: version.to_string(),
            url: release.installer_url,
        },
        version,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn release_json(commitish: &str, body: &str, assets: &[&str]) -> Vec<u8> {
        let assets: Vec<_> = assets
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "state": "uploaded",
                    "browser_download_url": format!("https://github.com/o/r/releases/download/t/{name}"),
                })
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "target_commitish": commitish,
            "body": body,
            "assets": assets,
        }))
        .unwrap()
    }

    #[test]
    fn test_parse_release_prefers_body_sha() {
        let json = release_json(
            "main",
            &format!("Built\nsha: {SHA}\n"),
            &["Zed-aarch64.dmg", REMOTE_SERVER_ASSET],
        );
        let release = parse_release(&json, "macos", "aarch64").unwrap().unwrap();
        assert_eq!(release.commit_sha, SHA);
        assert!(release.installer_url.ends_with("Zed-aarch64.dmg"));
    }

    #[test]
    fn test_parse_release_falls_back_to_target_commitish() {
        let json = release_json(SHA, "no sha line", &["Zed-x86_64.exe", REMOTE_SERVER_ASSET]);
        let release = parse_release(&json, "windows", "x86_64").unwrap().unwrap();
        assert_eq!(release.commit_sha, SHA);
        assert!(release.installer_url.ends_with("Zed-x86_64.exe"));
    }

    #[test]
    fn test_asset_selection_per_platform() {
        let json = release_json(SHA, "", &["Zed-aarch64.dmg", REMOTE_SERVER_ASSET]);
        assert!(parse_release(&json, "macos", "aarch64").unwrap().is_some());
        assert!(parse_release(&json, "windows", "x86_64").unwrap().is_none());
        assert!(parse_release(&json, "linux", "x86_64").is_err());
        assert!(parse_release(&json, "macos", "x86_64").is_err());
    }

    #[test]
    fn test_incomplete_release_is_skipped() {
        let missing_server = release_json(SHA, "", &["Zed-aarch64.dmg"]);
        assert!(
            parse_release(&missing_server, "macos", "aarch64")
                .unwrap()
                .is_none()
        );

        let missing_sha = release_json("main", "", &["Zed-aarch64.dmg", REMOTE_SERVER_ASSET]);
        assert!(
            parse_release(&missing_sha, "macos", "aarch64")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_is_newer_compares_commit_shas() {
        assert!(!is_newer(SHA, None, SHA));
        assert!(is_newer(
            "fedcba9876543210fedcba9876543210fedcba98",
            None,
            SHA
        ));
        assert!(!is_newer("other", Some("0123456"), SHA));
        assert!(is_newer(SHA, Some("fedcba9"), SHA));
    }

    #[test]
    fn test_fork_version_carries_short_sha() {
        let installed = Version::parse("0.231.0").unwrap();
        let version = fork_version(&installed, SHA).unwrap();
        assert_eq!(version.build.as_str(), "0123456");
        assert_eq!(version.major, 0);
    }

    #[test]
    fn test_validate_repository() {
        assert!(validate_repository("AaronAmelink/zed").is_ok());
        assert!(validate_repository("a/b/c").is_err());
        assert!(validate_repository("a b/c").is_err());
        assert!(validate_repository("").is_err());
    }

    #[test]
    fn test_uses_fork_releases() {
        assert!(uses_fork_releases(ReleaseChannel::Dev, "macos", "aarch64"));
        assert!(uses_fork_releases(ReleaseChannel::Dev, "windows", "x86_64"));
        assert!(!uses_fork_releases(ReleaseChannel::Dev, "linux", "x86_64"));
        assert!(!uses_fork_releases(
            ReleaseChannel::Stable,
            "macos",
            "aarch64"
        ));
    }
}
