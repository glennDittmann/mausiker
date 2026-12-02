use std::{
    fmt::Write,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, de::DeserializeOwned};

const API_ROOT: &str = "https://musicbrainz.org/ws/2";
const USER_AGENT: &str = "mausiker/0.1.0 (https://github.com/glennDittmann/mausiker)";
static LAST_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlbumMatch {
    pub title: String,
    pub artist: String,
    pub release_date: Option<String>,
    pub track_count: Option<u32>,
    pub country: Option<String>,
    pub format: Option<String>,
    pub score: Option<u32>,
    pub genres: Vec<String>,
}

pub fn find_album(title: &str, artist: &str) -> Result<Option<AlbumMatch>, String> {
    let query = format!("release:\"{title}\" AND artist:\"{artist}\"");
    let url = format!(
        "{API_ROOT}/release?query={}&limit=5&fmt=json",
        percent_encode(&query)
    );
    let response: SearchResponse = request_json(&url)?;
    let Some(release) = response
        .releases
        .into_iter()
        .max_by_key(|release| match_score(release, title, artist))
    else {
        return Ok(None);
    };
    let genres = match release
        .release_group
        .as_ref()
        .and_then(|group| group.id.as_deref())
    {
        Some(release_group_id) => find_release_group_genres(release_group_id)?,
        None => Vec::new(),
    };

    Ok(Some(AlbumMatch::from_release(release, genres)))
}

fn find_release_group_genres(release_group_id: &str) -> Result<Vec<String>, String> {
    let url = format!(
        "{API_ROOT}/release-group/{}?inc=genres&fmt=json",
        percent_encode(release_group_id)
    );
    let response: GenreResponse = request_json(&url)?;
    Ok(ranked_genres(response.genres))
}

fn ranked_genres(mut genres: Vec<Genre>) -> Vec<String> {
    genres.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.name.cmp(&right.name))
    });
    genres.into_iter().map(|genre| genre.name).collect()
}

struct ApiResponse {
    status: u16,
    retry_after: Option<String>,
    rate_limit_zone: Option<String>,
    rate_limit_who: Option<String>,
    body: String,
}

fn request_json<T: DeserializeOwned>(url: &str) -> Result<T, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        .build()
        .into();
    request_with_retries(
        || {
            wait_for_request_slot();
            let mut response = agent
                .get(url)
                .header("User-Agent", USER_AGENT)
                .call()
                .map_err(|error| format!("MusicBrainz request failed: {error}"))?;
            let header = |name| {
                response
                    .headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            let status = response.status().as_u16();
            let retry_after = header("retry-after");
            let rate_limit_zone = header("x-ratelimit-zone");
            let rate_limit_who = header("x-ratelimit-who");
            let body = if (200..300).contains(&status) {
                response
                    .body_mut()
                    .with_config()
                    .limit(2 * 1024 * 1024)
                    .read_to_string()
                    .map_err(|error| format!("Could not read MusicBrainz response: {error}"))?
            } else {
                String::new()
            };
            Ok(ApiResponse {
                status,
                retry_after,
                rate_limit_zone,
                rate_limit_who,
                body,
            })
        },
        thread::sleep,
    )
}

// Three total attempts. Never retry sooner than Retry-After; if the server asks
// for a long wait or supplies a date, stop and show that value instead.
fn request_with_retries<T: DeserializeOwned>(
    mut fetch: impl FnMut() -> Result<ApiResponse, String>,
    mut sleep: impl FnMut(Duration),
) -> Result<T, String> {
    for attempt in 0..3 {
        let response = fetch()?;
        if (200..300).contains(&response.status) {
            return serde_json::from_str(&response.body)
                .map_err(|error| format!("Could not parse MusicBrainz response: {error}"));
        }
        if attempt < 2 && matches!(response.status, 429 | 502 | 503 | 504) {
            let delay = match response.retry_after.as_deref() {
                None => Some(2 << attempt),
                Some(value) => value
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|seconds| *seconds <= 60)
                    .map(|seconds| seconds.max(2 << attempt)),
            };
            if let Some(seconds) = delay {
                sleep(Duration::from_secs(seconds));
                continue;
            }
        }
        let mut message = format!(
            "MusicBrainz HTTP {} after {} attempt(s).",
            response.status,
            attempt + 1
        );
        if let Some(zone) = response.rate_limit_zone {
            message.push_str(&format!(" Rate-limit zone: {zone}."));
        }
        if let Some(who) = response.rate_limit_who {
            message.push_str(&format!(" Limiter: {who}."));
        }
        if let Some(after) = response.retry_after {
            message.push_str(&format!(" Retry-After: {after}."));
        }
        message.push_str(" Try later. For artwork, place cover.jpg or cover.png in the album folder and press a to bypass online lookup.");
        return Err(message);
    }
    unreachable!("the final attempt always returns")
}

fn wait_for_request_slot() {
    let mut last_request = LAST_REQUEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(delay) = last_request
        .as_ref()
        .and_then(|last| Duration::from_millis(1100).checked_sub(last.elapsed()))
    {
        // Holding the lock while waiting also serializes concurrently started lookups.
        thread::sleep(delay);
    }
    *last_request = Some(Instant::now());
}

fn match_score(release: &Release, title: &str, artist: &str) -> u32 {
    let title_match = release.title.eq_ignore_ascii_case(title) as u32 * 10_000;
    let artist_match =
        artist_name(&release.artist_credit).eq_ignore_ascii_case(artist) as u32 * 1_000;
    let release_score = score_value(&release.score).unwrap_or(0);
    title_match + artist_match + release_score
}

impl From<Release> for AlbumMatch {
    fn from(release: Release) -> Self {
        Self::from_release(release, Vec::new())
    }
}

impl AlbumMatch {
    fn from_release(release: Release, genres: Vec<String>) -> Self {
        let score = score_value(&release.score);
        Self {
            title: release.title,
            artist: artist_name(&release.artist_credit),
            release_date: release.date.or(release
                .release_group
                .and_then(|group| group.first_release_date)),
            track_count: release.track_count,
            country: release.country,
            format: release.media.into_iter().find_map(|medium| medium.format),
            score,
            genres,
        }
    }
}

fn score_value(score: &Option<serde_json::Value>) -> Option<u32> {
    match score.as_ref()? {
        serde_json::Value::Number(score) => score.as_u64().and_then(|score| score.try_into().ok()),
        serde_json::Value::String(score) => score.parse().ok(),
        _ => None,
    }
}

fn artist_name(credits: &[ArtistCredit]) -> String {
    credits
        .iter()
        .map(|credit| format!("{}{}", credit.name, credit.joinphrase))
        .collect()
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => write!(encoded, "%{byte:02X}").expect("writing to a string cannot fail"),
        }
    }
    encoded
}

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    releases: Vec<Release>,
}

#[derive(Deserialize)]
struct Release {
    id: Option<String>,
    title: String,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<ArtistCredit>,
    date: Option<String>,
    #[serde(rename = "track-count")]
    track_count: Option<u32>,
    country: Option<String>,
    #[serde(default)]
    media: Vec<Medium>,
    score: Option<serde_json::Value>,
    #[serde(rename = "release-group")]
    release_group: Option<ReleaseGroup>,
}

/// Artwork lookup is deliberately stricter than the metadata comparison.
pub fn artwork_release(title: &str, artist: &str) -> Result<String, String> {
    let escape = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"");
    let query = format!(
        "release:\"{}\" AND artist:\"{}\"",
        escape(title),
        escape(artist)
    );
    let response: SearchResponse = request_json(&format!(
        "{API_ROOT}/release?query={}&limit=25&fmt=json",
        percent_encode(&query)
    ))?;
    response
        .releases
        .into_iter()
        .filter(|release| {
            release.title.eq_ignore_ascii_case(title)
                && artist_name(&release.artist_credit).eq_ignore_ascii_case(artist)
        })
        .max_by_key(|release| score_value(&release.score).unwrap_or(0))
        .and_then(|release| release.id)
        .filter(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .ok_or_else(|| {
            "No exact artist/title match; place cover.jpg in the album directory.".into()
        })
}

#[derive(Deserialize)]
struct ArtistCredit {
    name: String,
    #[serde(default)]
    joinphrase: String,
}

#[derive(Deserialize)]
struct Medium {
    format: Option<String>,
}

#[derive(Deserialize)]
struct ReleaseGroup {
    id: Option<String>,
    #[serde(rename = "first-release-date")]
    first_release_date: Option<String>,
}

#[derive(Deserialize)]
struct GenreResponse {
    #[serde(default)]
    genres: Vec<Genre>,
}

#[derive(Deserialize)]
struct Genre {
    name: String,
    #[serde(default)]
    count: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, retry_after: Option<&str>) -> ApiResponse {
        ApiResponse {
            status,
            retry_after: retry_after.map(str::to_owned),
            rate_limit_zone: Some("search".into()),
            rate_limit_who: Some("search-shed".into()),
            body: r#"{"releases":[]}"#.into(),
        }
    }

    #[test]
    fn retries_temporary_errors_and_honors_server_delay() {
        let mut responses = vec![
            response(503, Some("7")),
            response(503, Some("1")),
            response(200, None),
        ]
        .into_iter();
        let mut delays = Vec::new();
        let result: SearchResponse =
            request_with_retries(|| Ok(responses.next().unwrap()), |delay| delays.push(delay))
                .unwrap();
        assert!(result.releases.is_empty());
        assert_eq!(delays, vec![Duration::from_secs(7), Duration::from_secs(4)]);
        assert!(responses.next().is_none());
    }

    #[test]
    fn persistent_overload_stops_after_three_attempts_and_reports_limiter() {
        let mut calls = 0;
        let mut delays = Vec::new();
        let result: Result<SearchResponse, _> = request_with_retries(
            || {
                calls += 1;
                Ok(response(503, None))
            },
            |delay| delays.push(delay),
        );
        let error = result.err().unwrap();
        assert_eq!(calls, 3);
        assert_eq!(delays, vec![Duration::from_secs(2), Duration::from_secs(4)]);
        assert!(error.contains("search-shed"));
        assert!(error.contains("cover.jpg"));
    }

    #[test]
    fn permanent_errors_and_long_server_waits_are_not_retried() {
        for (status, after) in [
            (404, None),
            (503, Some("120")),
            (429, Some("Wed, 02 Dec 2026 20:00:00 GMT")),
        ] {
            let mut calls = 0;
            let result: Result<SearchResponse, _> = request_with_retries(
                || {
                    calls += 1;
                    Ok(response(status, after))
                },
                |_| panic!("must not retry"),
            );
            assert!(result.is_err());
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn encodes_a_musicbrainz_search_query() {
        assert_eq!(
            percent_encode("release:\"A & B\""),
            "release%3A%22A%20%26%20B%22"
        );
    }

    #[test]
    fn parses_the_best_release_metadata() {
        let response: SearchResponse = serde_json::from_str(
            r#"{"releases":[{"title":"Illmatic","artist-credit":[{"name":"Nas"}],"date":"1994-04-19","track-count":10,"country":"US","media":[{"format":"CD"}],"score":"100"}]}"#,
        )
        .unwrap();
        let album = AlbumMatch::from(response.releases.into_iter().next().unwrap());

        assert_eq!(album.title, "Illmatic");
        assert_eq!(album.artist, "Nas");
        assert_eq!(album.release_date.as_deref(), Some("1994-04-19"));
        assert_eq!(album.track_count, Some(10));
        assert_eq!(album.format.as_deref(), Some("CD"));
        assert!(album.genres.is_empty());
    }

    #[test]
    fn ranks_release_group_genres_by_vote_count() {
        let response: GenreResponse = serde_json::from_str(
            r#"{"genres":[{"name":"rap","count":3},{"name":"hip hop","count":12},{"name":"east coast hip hop","count":7}]}"#,
        )
        .unwrap();

        assert_eq!(
            ranked_genres(response.genres),
            ["hip hop", "east coast hip hop", "rap"]
        );
    }
}
