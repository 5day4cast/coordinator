//! The site's songs: the audio files in a public S3 folder, listed now and then so that one
//! dropped in plays without a restart. Players' browsers stream them from there.

use std::{sync::Arc, time::Duration};

use anyhow::ensure;
use reqwest::{redirect::Policy, StatusCode, Url};

use super::{ndfd::between, refresh_cache::RefreshCache};

const USER_AGENT: &str = concat!("coordinator/", env!("CARGO_PKG_VERSION"));
const REFRESH_AFTER: Duration = Duration::from_secs(5 * 60);
/// A listing is at most 1,000 files.
// ponytail: reads the first page of the listing; follow its continuation token past that.
const MAX_BYTES: usize = 2_000_000;
const AUDIO: &[&str] = &[
    ".mp3", ".m4a", ".aac", ".ogg", ".opus", ".wav", ".flac", ".webm",
];

#[derive(Clone)]
pub struct Music {
    folder: Url,
    songs: Arc<RefreshCache<&'static str, Vec<String>>>,
}

impl Music {
    pub fn new(folder: Url) -> Self {
        Self {
            folder,
            songs: Arc::new(RefreshCache::new()),
        }
    }

    pub fn folder(&self) -> &str {
        self.folder.as_str()
    }

    /// The songs' addresses as last listed, without waiting; none until a first listing succeeds.
    pub fn songs(&self) -> Vec<String> {
        let folder = self.folder.clone();
        self.songs
            .refresh("songs", REFRESH_AFTER, move || list(folder));
        self.songs
            .peek(&"songs")
            .map(|listed| listed.value.clone())
            .unwrap_or_default()
    }
}

async fn list(folder: Url) -> anyhow::Result<Vec<String>> {
    // S3's global address redirects to the bucket's regional one, which the pages'
    // Content-Security-Policy would block for the songs.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .user_agent(USER_AGENT)
        .build()?;
    let mut response = client.get(listing(&folder)).send().await?;
    ensure!(
        response.status() == StatusCode::OK,
        "listing the songs got {}; the bucket must let anyone list their folder",
        response.status()
    );
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        ensure!(body.len() <= MAX_BYTES, "the list of songs is too long");
    }
    let xml = String::from_utf8(body)?;
    ensure!(xml.contains("<ListBucketResult"), "not a list of songs");
    Ok(songs(&folder, &xml))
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

fn songs(folder: &Url, xml: &str) -> Vec<String> {
    let origin = folder.origin().ascii_serialization();
    between(xml, "<Key>", "</Key>")
        .filter(|key| {
            let key = key.to_ascii_lowercase();
            AUDIO.iter().any(|audio| key.ends_with(audio))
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
    async fn the_audio_files_in_the_folder_are_the_songs() {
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
            list(folder).await.unwrap(),
            [
                format!("{origin}/5day%20Songs/song1.mp3"),
                format!("{origin}/5day%20Songs/A%2BB%20%231%3F.MP3"),
            ]
        );
    }

    /// A refused listing is an error, which keeps the last list, and not an empty one.
    #[tokio::test]
    async fn anything_but_a_listing_is_an_error() {
        let refused = serve(Router::new().route("/", get(|| async { StatusCode::FORBIDDEN })));
        assert!(list(refused.await).await.is_err());
        let moved = serve(Router::new().route(
            "/",
            get(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/elsewhere")]) }),
        ));
        assert!(list(moved.await).await.is_err());
        let page = serve(Router::new().route("/", get(|| async { "<html></html>" })));
        assert!(list(page.await).await.is_err());
    }
}
