use std::collections::HashMap;

use ahash::RandomState;
use anyhow::Result;
use futures::TryStreamExt;
use sqlx::types::Json;
use sqlx::{Executor, Pool, Postgres, query_file, query_file_as};

use crate::models::{DownloadGroup, TmdbMatch};
use crate::seasons::{self, CachedSeason, Numbering, SeasonCount, SeasonOverride, Target};

/// What is known about the show of a release title.
#[derive(Debug)]
pub(crate) struct TitleMapping {
    pub tmdb_id: u32,
    pub season_override: Option<SeasonOverride>,
    /// Empty until the show's seasons have been fetched.
    pub counts: Vec<SeasonCount>,
    /// Whether the show was fetched more than a day ago.
    pub show_is_old: bool,
}

impl TitleMapping {
    /// How the releases of the title are numbered. A manual correction wins over what the title
    /// implies.
    fn numbering(&self, title: &str) -> Numbering<'_> {
        self.season_override.map_or_else(
            || Numbering::from_title(title, &self.counts),
            Numbering::Corrected,
        )
    }
}

/// A row of `mappings_for_titles.sql`.
struct MappingRow {
    title: String,
    tmdb_id: i32,
    season_number: Option<i32>,
    episode_offset: Option<i32>,
    seasons: Option<Json<Vec<SeasonCount>>>,
    show_is_old: bool,
}

impl MappingRow {
    /// The manual correction, if both of its columns are set and the season is not negative.
    fn season_override(&self) -> Option<SeasonOverride> {
        Some(SeasonOverride {
            season: u32::try_from(self.season_number?).ok()?,
            episode_offset: self.episode_offset?,
        })
    }

    /// The mapping, keyed by its title.
    fn into_entry(self) -> (String, TitleMapping) {
        let season_override = self.season_override();
        let mapping = TitleMapping {
            tmdb_id: self.tmdb_id.cast_unsigned(),
            season_override,
            counts: self.seasons.map_or_default(|seasons| seasons.0),
            show_is_old: self.show_is_old,
        };
        (self.title, mapping)
    }
}

/// A cached season and whether it was fetched more than a day ago.
#[derive(Debug)]
pub(crate) struct StoredSeason {
    pub season: CachedSeason,
    pub is_old: bool,
}

/// A row of `seasons_for_titles.sql`.
struct SeasonRow {
    tmdb_id: i32,
    season_number: i32,
    data: Json<CachedSeason>,
    is_old: bool,
}

impl SeasonRow {
    /// The season, keyed by show id and season number.
    fn into_entry(self) -> ((u32, u32), StoredSeason) {
        let key = (
            self.tmdb_id.cast_unsigned(),
            self.season_number.cast_unsigned(),
        );
        let stored = StoredSeason {
            season: self.data.0,
            is_old: self.is_old,
        };
        (key, stored)
    }
}

/// Everything cached that is needed to match the releases of some titles.
#[derive(Debug, Default)]
pub(crate) struct SeasonData {
    pub titles: HashMap<String, TitleMapping, RandomState>,
    /// Keyed by show id and season number.
    pub seasons: HashMap<(u32, u32), StoredSeason, RandomState>,
}

impl SeasonData {
    /// Returns where a release would be on TMDB, along with the id of its show.
    pub(crate) fn target(&self, group: &DownloadGroup) -> Option<(u32, Target)> {
        let mapping = self.titles.get(&group.title)?;
        let target = mapping.numbering(&group.title).locate(&group.variant)?;
        Some((mapping.tmdb_id, target))
    }

    /// Matches a release against the cached data.
    pub(crate) fn find(&self, group: &DownloadGroup) -> Option<TmdbMatch> {
        let (tmdb_id, target) = self.target(group)?;
        let stored = self.seasons.get(&(tmdb_id, target.season))?;
        seasons::verify(target, &group.variant, group.created_at, &stored.season)
    }
}

/// Loads the cached season data of the given titles.
pub(crate) async fn data_for_titles(
    pool: &Pool<Postgres>,
    titles: &[String],
) -> Result<SeasonData> {
    let mappings = query_file_as!(
        MappingRow,
        "queries/seasons/mappings_for_titles.sql",
        titles
    )
    .fetch(pool)
    .map_ok(MappingRow::into_entry)
    .try_collect()
    .await?;
    let seasons = query_file_as!(SeasonRow, "queries/seasons/seasons_for_titles.sql", titles)
        .fetch(pool)
        .map_ok(SeasonRow::into_entry)
        .try_collect()
        .await?;
    Ok(SeasonData {
        titles: mappings,
        seasons,
    })
}

/// A manual correction for which the show's seasons or the corrected season are not cached.
#[derive(Debug)]
pub(crate) struct IncompleteOverride {
    pub tmdb_id: u32,
    /// The season the correction points to.
    pub season: u32,
    /// `None` until the show's seasons have been fetched.
    pub counts: Option<Vec<SeasonCount>>,
    /// Whether the show is missing or was fetched more than a day ago.
    pub show_is_old: bool,
    pub season_is_cached: bool,
}

/// A row of `incomplete_overrides.sql`.
struct IncompleteOverrideRow {
    tmdb_id: i32,
    season_number: i32,
    seasons: Option<Json<Vec<SeasonCount>>>,
    show_is_old: bool,
    season_is_cached: bool,
}

impl From<IncompleteOverrideRow> for IncompleteOverride {
    fn from(row: IncompleteOverrideRow) -> Self {
        Self {
            tmdb_id: row.tmdb_id.cast_unsigned(),
            season: row.season_number.cast_unsigned(),
            counts: row.seasons.map(|seasons| seasons.0),
            show_is_old: row.show_is_old,
            season_is_cached: row.season_is_cached,
        }
    }
}

/// Returns the manual corrections, of any title, that still lack cached data.
pub(crate) async fn incomplete_overrides<'e, E>(executor: E) -> Result<Vec<IncompleteOverride>>
where
    E: Executor<'e, Database = Postgres>,
{
    let overrides = query_file_as!(
        IncompleteOverrideRow,
        "queries/seasons/incomplete_overrides.sql"
    )
    .fetch(executor)
    .map_ok(IncompleteOverride::from)
    .try_collect()
    .await?;
    Ok(overrides)
}

pub(crate) async fn upsert_season<'e, E>(
    executor: E,
    tmdb_id: u32,
    season: &CachedSeason,
) -> Result<()>
where
    E: Executor<'e, Database = Postgres>,
{
    query_file!(
        "queries/seasons/upsert_season.sql",
        tmdb_id.cast_signed(),
        season.number.cast_signed(),
        Json(season) as _
    )
    .execute(executor)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_correction_wins_over_the_title() {
        let correction = SeasonOverride {
            season: 1,
            episode_offset: 28,
        };
        let mut mapping = TitleMapping {
            tmdb_id: 7,
            season_override: None,
            counts: Vec::new(),
            show_is_old: false,
        };

        assert_eq!(mapping.numbering("Show S2"), Numbering::Season(2));
        mapping.season_override = Some(correction);
        assert_eq!(
            mapping.numbering("Show S2"),
            Numbering::Corrected(correction)
        );
    }
}
