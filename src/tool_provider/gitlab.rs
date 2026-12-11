//! Slice of Gitlab's API that Foreman consumes.

use reqwest::{
    blocking::Client,
    header::{ACCEPT, USER_AGENT},
};
use serde::{Deserialize, Serialize};

use super::{
    github::parse_next_link, retry::send_with_retry, Release, ReleaseAsset, ToolProviderImpl,
};
use crate::{
    auth_store::AuthStore,
    error::{ForemanError, ForemanResult},
    paths::ForemanPaths,
};
use semver::VersionReq;
use url::Url;

#[derive(Debug, Default)]
pub struct GitlabProvider {
    paths: ForemanPaths,
}

impl GitlabProvider {
    pub fn new(paths: ForemanPaths) -> Self {
        Self { paths }
    }
}

impl ToolProviderImpl for GitlabProvider {
    fn get_releases(
        &self,
        repo: &str,
        _host: &Url,
        _version_req: &VersionReq,
    ) -> ForemanResult<Vec<Release>> {
        let auth_store = AuthStore::load(&self.paths.auth_store())?;
        let first_url = format!(
            "https://gitlab.com/api/v4/projects/{}/releases?per_page=100",
            urlencoding::encode(repo)
        );

        get_all_releases(first_url, auth_store.gitlab().as_deref())
    }

    fn download_asset(&self, url: &str) -> ForemanResult<Vec<u8>> {
        let client = Client::new();
        let auth_store = AuthStore::load(&self.paths.auth_store())?;

        let build = || {
            let mut builder = client
                .get(url)
                .header(USER_AGENT, "Roblox/foreman")
                // Setting `Accept` is required to make the GitLab API return the actual
                // release asset instead of JSON metadata about the release.
                .header(ACCEPT, "application/octet-stream");
            if let Some(token) = &auth_store.gitlab() {
                builder = builder.header("PRIVATE-TOKEN", token);
            }
            builder
        };

        log::debug!("Downloading release asset {}", url);
        send_with_retry(url, build, |mut response| {
            let mut output = Vec::new();
            response.copy_to(&mut output).map(|_| output)
        })
    }
}

/// Follows the `Link: rel="next"` header so that releases beyond the first page are listed too.
fn get_all_releases(first_url: String, token: Option<&str>) -> ForemanResult<Vec<Release>> {
    let client = Client::new();
    let mut all_releases: Vec<GitlabRelease> = Vec::new();
    let mut next_url = Some(first_url);

    while let Some(url) = next_url.take() {
        let build = || {
            let mut builder = client.get(&url).header(USER_AGENT, "Roblox/foreman");
            if let Some(token) = token {
                builder = builder.header("PRIVATE-TOKEN", token);
            }
            builder
        };

        log::debug!("Downloading gitlab releases (url: {})", url);
        let (link, response_body) = send_with_retry(&url, build, |response| {
            let link = response
                .headers()
                .get("link")
                .and_then(|h| h.to_str().ok())
                .and_then(parse_next_link);
            response.text().map(|body| (link, body))
        })?;
        next_url = link;

        let releases: Vec<GitlabRelease> = serde_json::from_str(&response_body).map_err(|err| {
            ForemanError::unexpected_response_body(err.to_string(), response_body, url)
        })?;
        all_releases.extend(releases);
    }

    Ok(all_releases.into_iter().map(Into::into).collect())
}

#[derive(Debug, Serialize, Deserialize)]
struct GitlabRelease {
    pub name: String,
    pub tag_name: String,
    pub upcoming_release: bool,
    pub assets: ReleaseAssets,
}

#[derive(Debug, Serialize, Deserialize)]
struct ReleaseAssets {
    links: Vec<GitlabAsset>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GitlabAsset {
    pub url: String,
    pub name: String,
}

impl From<GitlabRelease> for Release {
    fn from(release: GitlabRelease) -> Self {
        Release {
            tag_name: release.tag_name,
            prerelease: release.upcoming_release,
            assets: release.assets.links.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<GitlabAsset> for ReleaseAsset {
    fn from(asset: GitlabAsset) -> Self {
        ReleaseAsset {
            url: asset.url,
            name: asset.name,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    fn release_json(tag: &str) -> String {
        format!(
            r#"{{"name":"{tag}","tag_name":"{tag}","upcoming_release":false,"assets":{{"links":[]}}}}"#
        )
    }

    #[test]
    fn lists_releases_from_every_page() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let page = |body: String, link: Option<String>| {
            let link = link
                .map(|url| format!("Link: <{url}>; rel=\"next\"\r\n"))
                .unwrap_or_default();
            format!(
                "HTTP/1.1 200 OK\r\n{link}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let responses = vec![
            page(
                format!("[{}]", release_json("v2.0.0")),
                Some(format!("{base}/page2")),
            ),
            page(format!("[{}]", release_json("v1.0.0")), None),
        ];
        thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let releases = get_all_releases(format!("{base}/releases"), None).unwrap();

        let tags: Vec<_> = releases.iter().map(|r| r.tag_name.as_str()).collect();
        assert_eq!(tags, ["v2.0.0", "v1.0.0"]);
    }
}
