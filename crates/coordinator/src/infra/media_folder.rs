//! A public S3 folder of the site's media: the music button's songs, or the Watch party's
//! satellite loops. It is listed now and then so that a file dropped in plays without a restart,
//! and players' browsers stream the files from there.

use std::{sync::Arc, time::Duration};

use anyhow::ensure;
use reqwest::{redirect::Policy, StatusCode, Url};

use super::{ndfd::between, refresh_cache::RefreshCache};

const USER_AGENT: &str = concat!("coordinator/", env!("CARGO_PKG_VERSION"));
const REFRESH_AFTER: Duration = Duration::from_secs(5 * 60);
/// A listing is at most 1,000 files.
// ponytail: reads the first page of the listing; follow its continuation token past that.
const MAX_BYTES: usize = 2_000_000;
pub const AUDIO: &[&str] = &[
    ".mp3", ".m4a", ".aac", ".ogg", ".opus", ".wav", ".flac", ".webm",
];
pub const VIDEO: &[&str] = &[".mp4", ".webm"];

#[derive(Clone)]
pub struct MediaFolder {
    folder: Url,
    /// The endings, in lower case, of the files it plays.
    kinds: &'static [&'static str],
    files: Arc<RefreshCache<&'static str, Vec<String>>>,
}

impl MediaFolder {
    pub fn new(folder: Url, kinds: &'static [&'static str]) -> Self {
        Self {
            folder,
            kinds,
            files: Arc::new(RefreshCache::new()),
        }
    }

    pub fn folder(&self) -> &str {
        self.folder.as_str()
    }

    /// The files' addresses as last listed, without waiting; none until a first listing succeeds.
    pub fn files(&self) -> Vec<String> {
        let (folder, kinds) = (self.folder.clone(), self.kinds);
        self.files
            .refresh("files", REFRESH_AFTER, move || list(folder, kinds));
        self.files
            .peek(&"files")
            .map(|listed| listed.value.clone())
            .unwrap_or_default()
    }

    /// Wait up to `wait` for a first or due listing, then return the cached files.
    pub async fn files_wait(&self, wait: Duration) -> Vec<String> {
        let (folder, kinds) = (self.folder.clone(), self.kinds);
        self.files
            .get_fresh("files", REFRESH_AFTER, wait, move || list(folder, kinds))
            .await
            .value()
            .cloned()
            .unwrap_or_default()
    }
}

async fn list(folder: Url, kinds: &[&str]) -> anyhow::Result<Vec<String>> {
    // S3's global address redirects to the bucket's regional one, which the pages'
    // Content-Security-Policy would block for the files.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .user_agent(USER_AGENT)
        .build()?;
    let mut response = client.get(listing(&folder)).send().await?;
    ensure!(
        response.status() == StatusCode::OK,
        "listing {folder} got {}; the bucket must let anyone list the folder",
        response.status()
    );
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        ensure!(body.len() <= MAX_BYTES, "the list of {folder} is too long");
    }
    let xml = String::from_utf8(body)?;
    ensure!(
        xml.contains("<ListBucketResult"),
        "{folder} is not a folder listing"
    );
    Ok(files(&folder, kinds, &xml))
}

/// Where S3 lists the files in `folder` itself, with their names URL-encoded.
fn listing(folder: &Url) -> Url {
    let path = folder.path().trim_matches('/');
    let mut prefix = path.replace('+', "%2B").replace('&', "%26");
    if !prefix.is_empty() {
        prefix.push('/');
    }
    let mut listing = folder.clone();
    listing.set_path("/");
    listing.set_query(Some(&format!(
        "list-type=2&delimiter=/&encoding-type=url&prefix={prefix}"
    )));
    listing
}

fn files(folder: &Url, kinds: &[&str], xml: &str) -> Vec<String> {
    let origin = folder.origin().ascii_serialization();
    between(xml, "<Key>", "</Key>")
        .filter(|key| {
            let key = key.to_ascii_lowercase();
            kinds.iter().any(|kind| key.ends_with(kind))
        })
        // The listing writes a space as a plus, which a path would keep.
        .map(|key| format!("{origin}/{}", key.replace('+', "%20")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::Uri, routing::get, Router};

    const LISTING: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
        <ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>songs</Name>
        <Prefix>5day+Songs/</Prefix><Delimiter>/</Delimiter><EncodingType>url</EncodingType>
        <Contents><Key>5day+Songs/</Key><Size>0</Size></Contents>
        <Contents><Key>5day+Songs/song1.mp3</Key><Size>10</Size></Contents>
        <Contents><Key>5day+Songs/A%2BB+%231%3F.MP3</Key><Size>10</Size></Contents>
        <Contents><Key>5day+Songs/cover.jpg</Key><Size>10</Size></Contents>
        <Contents><Key>5day+Songs/2019-06-24+Raikoke+-+GOES-17.mp4</Key><Size>10</Size></Contents>
        </ListBucketResult>"#;

    async fn serve(router: Router) -> Url {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Url::parse(&format!("http://{address}/5day Songs")).unwrap()
    }

    #[test]
    fn a_folder_is_listed_by_its_path() {
        for (folder, prefix) in [
            ("https://songs.example/5day Songs", "5day%20Songs/"),
            ("https://songs.example/5day Songs/", "5day%20Songs/"),
            ("https://songs.example/a/b+c&d", "a/b%2Bc%26d/"),
            ("https://songs.example", ""),
        ] {
            assert_eq!(
                listing(&Url::parse(folder).unwrap()).as_str(),
                format!(
                    "https://songs.example/?list-type=2&delimiter=/&encoding-type=url&prefix={prefix}"
                )
            );
        }
    }

    #[tokio::test]
    async fn a_folder_lists_only_the_files_of_its_kind() {
        let folder = serve(Router::new().route(
            "/",
            get(|uri: Uri| async move {
                assert!(uri.query().unwrap().ends_with("prefix=5day%20Songs/"));
                LISTING
            }),
        ))
        .await;
        let origin = folder.origin().ascii_serialization();
        assert_eq!(
            list(folder.clone(), AUDIO).await.unwrap(),
            [
                format!("{origin}/5day%20Songs/song1.mp3"),
                format!("{origin}/5day%20Songs/A%2BB%20%231%3F.MP3"),
            ]
        );
        assert_eq!(
            list(folder, VIDEO).await.unwrap(),
            [format!(
                "{origin}/5day%20Songs/2019-06-24%20Raikoke%20-%20GOES-17.mp4"
            )]
        );
    }

    /// A refused listing is an error, which keeps the last list, and not an empty one.
    #[tokio::test]
    async fn anything_but_a_listing_is_an_error() {
        let refused = serve(Router::new().route("/", get(|| async { StatusCode::FORBIDDEN })));
        assert!(list(refused.await, AUDIO).await.is_err());
        let moved = serve(Router::new().route(
            "/",
            get(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/elsewhere")]) }),
        ));
        assert!(list(moved.await, AUDIO).await.is_err());
        let page = serve(Router::new().route("/", get(|| async { "<html></html>" })));
        assert!(list(page.await, AUDIO).await.is_err());
    }
}
