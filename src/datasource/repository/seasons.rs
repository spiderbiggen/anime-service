use std::collections::HashMap;

use ahash::RandomState;
use anyhow::Result;
use sqlx::types::Json;
use sqlx::{Executor, Pool, Postgres, query_file};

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

/// A cached season and whether it was fetched more than a day ago.
#[derive(Debug)]
pub(crate) struct StoredSeason {
    pub season: CachedSeason,
    pub is_old: bool,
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
    let mappings = query_file!("queries/seasons/mappings_for_titles.sql", titles)
        .fetch_all(pool)
        .await?;
    let seasons = query_file!("queries/seasons/seasons_for_titles.sql", titles)
        .fetch_all(pool)
        .await?;
    Ok(SeasonData {
        titles: mappings
            .into_iter()
            .map(|row| {
                let season_override = row.season_number.zip(row.episode_offset).and_then(
                    |(season, episode_offset)| {
                        Some(SeasonOverride {
                            season: u32::try_from(season).ok()?,
                            episode_offset,
                        })
                    },
                );
                let mapping = TitleMapping {
                    tmdb_id: row.tmdb_id.cast_unsigned(),
                    season_override,
                    counts: row.seasons.map_or_default(|seasons| seasons.0),
                    show_is_old: row.show_is_old,
                };
                (row.title, mapping)
            })
            .collect(),
        seasons: seasons
            .into_iter()
            .map(|row| {
                let key = (
                    row.tmdb_id.cast_unsigned(),
                    row.season_number.cast_unsigned(),
                );
                let stored = StoredSeason {
                    season: row.data.0,
                    is_old: row.is_old,
                };
                (key, stored)
            })
            .collect(),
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

/// Returns the manual corrections, of any title, that still lack cached data.
pub(crate) async fn incomplete_overrides<'e, E>(executor: E) -> Result<Vec<IncompleteOverride>>
where
    E: Executor<'e, Database = Postgres>,
{
    let rows = query_file!("queries/seasons/incomplete_overrides.sql")
        .fetch_all(executor)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| IncompleteOverride {
            tmdb_id: row.tmdb_id.cast_unsigned(),
            season: row.season_number.cast_unsigned(),
            counts: row.seasons.map(|seasons| seasons.0),
            show_is_old: row.show_is_old,
            season_is_cached: row.season_is_cached,
        })
        .collect())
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
