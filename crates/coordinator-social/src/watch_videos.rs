//! Watch party video channel curation: auto-updating NOAA GOES loops ("Orbit Today") and
//! manually curated clips ("Satellite Classics", from `ui_settings.loops`).
//!
//! By default each channel runs its built-in lineup (`ChannelSelection::Default`): 38 wide +
//! regional NOAA loops for "Orbit Today", and all clips discovered in the configured
//! media folder for "Satellite Classics". Operators can switch either channel to a curated subset from
//! `/admin/watch-videos`, persisted in the users SQLite database.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::Row;
use time::{format_description::well_known::Rfc3339, OffsetDateTime, UtcOffset};

use coordinator_core::satellite::{live_loop_options, loop_hours, LiveLoopOption};
use coordinator_core::watch_videos::format_utc_hhmm;
pub use coordinator_core::watch_videos::{
    parse_highlight_option, ChannelSelection, ChannelState, HighlightOption, WatchLoopItem,
    WatchLoops, WatchVideoChannel,
};
use coordinator_infra::{db::DBConnection, satellite_manifest::SatelliteManifest};

use crate::SocialError as Error;

/// Resolve one live NOAA GOES option to its current playback URL (R2 CDN when synced, local
/// `/satellite/{sector}/{view}` fallback otherwise) and caption.
pub fn resolve_live_option(
    option: &LiveLoopOption,
    manifest: Option<&SatelliteManifest>,
) -> WatchLoopItem {
    let (url, updated_at) = match manifest.and_then(|m| m.entry_for(&option.key)) {
        Some((cdn_url, ts)) => (cdn_url, ts),
        None => (
            format!("/satellite/{}/{}", option.sector, option.view),
            None,
        ),
    };
    let hours = loop_hours(option.sector, option.view);
    let about = match updated_at.as_deref().and_then(format_utc_hhmm) {
        Some(hhmm) => format!("{} · {hhmm} · NOAA · Last {hours} hours", option.satellite),
        None => format!("{} · NOAA/NESDIS · Last {hours} hours", option.satellite),
    };
    WatchLoopItem {
        url,
        title: option.title.clone(),
        about,
    }
}

/// Resolve the active "Orbit Today" playlist for the Watch party.
pub fn resolve_live_loops(
    manifest: Option<&SatelliteManifest>,
    selection: &ChannelSelection,
) -> Vec<WatchLoopItem> {
    live_loop_options()
        .into_iter()
        .filter(|option| selection.is_selected(&option.key, option.default_enabled))
        .map(|option| resolve_live_option(&option, manifest))
        .collect()
}

/// Each region's own loops, for the "Satellite" channel, whichever ones "Orbit Today" plays.
pub fn resolve_region_loops(
    manifest: Option<&SatelliteManifest>,
) -> BTreeMap<&'static str, Vec<WatchLoopItem>> {
    let mut regions: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for option in live_loop_options().iter().filter(|o| o.default_enabled) {
        regions
            .entry(option.sector)
            .or_default()
            .push(resolve_live_option(option, manifest));
    }
    regions
}

/// Resolve the active "Satellite Classics" playlist from discovered media-folder URLs.
pub fn resolve_highlight_loops(
    urls: &[String],
    selection: &ChannelSelection,
) -> Vec<WatchLoopItem> {
    urls.iter()
        .map(|url| parse_highlight_option(url))
        .filter(|option| selection.is_selected(&option.key, true))
        .map(|option| WatchLoopItem {
            url: option.url,
            title: option.title,
            about: option.about,
        })
        .collect()
}

/// Persisted Watch party video channel curation, stored in the users SQLite database.
#[derive(Clone, Debug)]
pub struct WatchVideoStore {
    db: DBConnection,
}

impl WatchVideoStore {
    pub fn new(db: DBConnection) -> Self {
        Self { db }
    }

    pub async fn get(&self, channel: WatchVideoChannel) -> Result<ChannelState, Error> {
        let name = channel.as_str();
        // Single statement keeps the channel flag and its selected keys in one SQLite snapshot.
        let rows = sqlx::query(
            "SELECT c.curated, c.updated_at, s.item_key \
             FROM watch_video_channels c \
             LEFT JOIN watch_video_selections s ON s.channel = c.channel \
             WHERE c.channel = ? \
             ORDER BY s.item_key",
        )
        .bind(name)
        .fetch_all(self.db.read())
        .await?;
        let Some(first) = rows.first() else {
            return Ok(ChannelState::default());
        };
        let curated: i64 = first.try_get("curated")?;
        let updated_at: String = first.try_get("updated_at")?;
        if curated == 0 {
            return Ok(ChannelState {
                selection: ChannelSelection::Default,
                updated_at: Some(updated_at),
            });
        }
        let mut keys = BTreeSet::new();
        for row in rows {
            if let Some(key) = row.try_get::<Option<String>, _>("item_key")? {
                keys.insert(key);
            }
        }
        Ok(ChannelState {
            selection: ChannelSelection::Curated(keys),
            updated_at: Some(updated_at),
        })
    }

    #[sole_writer::write(conn)]
    pub async fn save_curated(
        &self,
        channel: WatchVideoChannel,
        keys: BTreeSet<String>,
        at: OffsetDateTime,
    ) -> Result<(), Error> {
        let name = channel.as_str();
        let updated_at = at
            .to_offset(UtcOffset::UTC)
            .format(&Rfc3339)
            .expect("UTC timestamp formats");
        sqlx::query(
            "INSERT INTO watch_video_channels (channel, curated, updated_at) \
             VALUES (?, 1, ?) \
             ON CONFLICT(channel) DO UPDATE SET curated = 1, updated_at = excluded.updated_at",
        )
        .bind(name)
        .bind(&updated_at)
        .execute(&mut *conn)
        .await?;
        sqlx::query("DELETE FROM watch_video_selections WHERE channel = ?")
            .bind(name)
            .execute(&mut *conn)
            .await?;
        for key in keys {
            sqlx::query("INSERT INTO watch_video_selections (channel, item_key) VALUES (?, ?)")
                .bind(name)
                .bind(key)
                .execute(&mut *conn)
                .await?;
        }
        Ok(())
    }

    #[sole_writer::write(conn)]
    pub async fn reset_default(
        &self,
        channel: WatchVideoChannel,
        at: OffsetDateTime,
    ) -> Result<(), Error> {
        let name = channel.as_str();
        let updated_at = at
            .to_offset(UtcOffset::UTC)
            .format(&Rfc3339)
            .expect("UTC timestamp formats");
        sqlx::query(
            "INSERT INTO watch_video_channels (channel, curated, updated_at) \
             VALUES (?, 0, ?) \
             ON CONFLICT(channel) DO UPDATE SET curated = 0, updated_at = excluded.updated_at",
        )
        .bind(name)
        .bind(&updated_at)
        .execute(&mut *conn)
        .await?;
        sqlx::query("DELETE FROM watch_video_selections WHERE channel = ?")
            .bind(name)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use time::macros::datetime;

    use super::*;
    use coordinator_infra::db::{DatabasePoolConfig, DatabaseType};

    async fn store() -> (TempDir, WatchVideoStore) {
        let dir = tempfile::tempdir().unwrap();
        let db = DBConnection::new(
            dir.path().to_str().unwrap(),
            "users",
            DatabasePoolConfig::testing(),
            DatabaseType::Users,
        )
        .await
        .unwrap();
        (dir, WatchVideoStore::new(db))
    }

    #[test]
    fn highlight_option_parses_dates_utf8_and_imagery() {
        let parsed = parse_highlight_option(
            "https://media.example/Satellite%20loops/2019-06-24%20The%20eruption%20of%20the%20volcano%20Raikoke%20-%20GOES-17%20Band%202%20(0.64%20%C2%B5m).mp4",
        );
        assert_eq!(
            parsed.key,
            "2019-06-24 The eruption of the volcano Raikoke - GOES-17 Band 2 (0.64 µm).mp4"
        );
        assert_eq!(parsed.date, "2019-06-24");
        assert_eq!(parsed.title, "The eruption of the volcano Raikoke");
        assert_eq!(parsed.imagery, "GOES-17 Band 2 (0.64 µm)");
        assert_eq!(
            parsed.about,
            "2019-06-24 · GOES-17 Band 2 (0.64 µm) · CSU/CIRA & NOAA"
        );

        let no_imagery = parse_highlight_option(
            "https://media.example/Satellite%20loops/2017-08-21%20Total%20Solar%20Eclipse.mp4",
        );
        assert_eq!(no_imagery.title, "Total Solar Eclipse");
        assert_eq!(no_imagery.about, "2017-08-21 · CSU/CIRA & NOAA");

        let plain = parse_highlight_option(
            "https://media.example/Satellite%20loops/Raikoke%20%2B%20ash.mp4",
        );
        assert_eq!(plain.title, "Raikoke + ash");
        assert_eq!(plain.about, "CSU/CIRA & NOAA");
    }

    #[test]
    fn resolve_live_loops_defaults_and_curated_filtering() {
        let default_loops = resolve_live_loops(None, &ChannelSelection::Default);
        // 14 wide + 12 regional GeoColor + 12 regional Lightning
        assert_eq!(default_loops.len(), 38);
        assert_eq!(default_loops[0].url, "/satellite/conus/geocolor");
        assert_eq!(default_loops[0].title, "Continental US — GeoColor");
        assert_eq!(
            default_loops[0].about,
            "GOES-19 · NOAA/NESDIS · Last 4 hours"
        );

        let curated = resolve_live_loops(
            None,
            &ChannelSelection::Curated(BTreeSet::from([
                "eus/geocolor".to_owned(),
                "ak/vapor".to_owned(),
                "unknown/view".to_owned(),
            ])),
        );
        assert_eq!(curated.len(), 2);
        assert_eq!(curated[0].url, "/satellite/eus/geocolor");
        assert_eq!(curated[1].url, "/satellite/ak/vapor");
        assert_eq!(curated[1].about, "GOES-18 · NOAA/NESDIS · Last 8 hours");
    }

    #[test]
    fn every_region_has_its_own_loops() {
        let regions = resolve_region_loops(None);
        for (sector, ..) in coordinator_core::satellite::SECTORS {
            let urls: Vec<_> = regions[sector].iter().map(|item| &item.url).collect();
            assert_eq!(
                urls,
                [
                    &format!("/satellite/{sector}/geocolor"),
                    &format!("/satellite/{sector}/lightning")
                ]
            );
        }
        // A city outside every region gets the whole country.
        assert_eq!(regions["conus"][0].title, "Continental US — GeoColor");
    }

    #[test]
    fn resolve_highlight_loops_supports_all_and_curated_subsets() {
        let urls = vec![
            "https://media.example/Satellite%20loops/2017-08-21%20Eclipse.mp4".to_owned(),
            "https://media.example/Satellite%20loops/2018-01-03%20Winter%20Bomb%20-%20Airmass.mp4"
                .to_owned(),
        ];
        let all = resolve_highlight_loops(&urls, &ChannelSelection::Default);
        assert_eq!(all.len(), 2);

        let one = resolve_highlight_loops(
            &urls,
            &ChannelSelection::Curated(BTreeSet::from(["2017-08-21 Eclipse.mp4".to_owned()])),
        );
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].title, "Eclipse");

        let none = resolve_highlight_loops(&urls, &ChannelSelection::Curated(BTreeSet::new()));
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn store_round_trips_curated_selection_and_reset() {
        let (_dir, store) = store().await;
        assert_eq!(
            store.get(WatchVideoChannel::Live).await.unwrap(),
            ChannelState::default()
        );
        assert_eq!(
            store.get(WatchVideoChannel::Highlights).await.unwrap(),
            ChannelState::default()
        );

        let keys = BTreeSet::from(["conus/geocolor".to_owned(), "ne/lightning".to_owned()]);
        store
            .save_curated(
                WatchVideoChannel::Live,
                keys.clone(),
                datetime!(2026-12-10 16:00 UTC),
            )
            .await
            .unwrap();

        let state = store.get(WatchVideoChannel::Live).await.unwrap();
        assert_eq!(state.selection, ChannelSelection::Curated(keys));
        assert_eq!(state.updated_at.as_deref(), Some("2026-12-10T16:00:00Z"));
        // Saving one channel does not affect the other.
        assert_eq!(
            store.get(WatchVideoChannel::Highlights).await.unwrap(),
            ChannelState::default()
        );

        // Replacing curated keys replaces prior rows completely.
        let smaller = BTreeSet::from(["eus/geocolor".to_owned()]);
        store
            .save_curated(
                WatchVideoChannel::Live,
                smaller.clone(),
                datetime!(2026-12-10 16:05 UTC),
            )
            .await
            .unwrap();
        assert_eq!(
            store.get(WatchVideoChannel::Live).await.unwrap().selection,
            ChannelSelection::Curated(smaller)
        );

        // Reset restores default mode and clears selected rows.
        store
            .reset_default(WatchVideoChannel::Live, datetime!(2026-12-10 16:10 UTC))
            .await
            .unwrap();
        let reset = store.get(WatchVideoChannel::Live).await.unwrap();
        assert_eq!(reset.selection, ChannelSelection::Default);
        assert_eq!(reset.updated_at.as_deref(), Some("2026-12-10T16:10:00Z"));
    }
}
