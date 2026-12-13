use crate::model::{
    Credit, CreditRole, Idiom, ProvenanceSource, name_key, normalize_iso_date, parse_year_prefix,
};
use crate::provider::{
    CatalogRelease, CatalogTrack, HttpTransport, MetadataProvider, ProviderError, percent_encode,
};
use serde::Deserialize;
use std::collections::HashSet;

const MB_BASE: &str = "https://musicbrainz.org/ws/2";
const RELEASE_INC: &str = "recordings+artists+labels+release-groups+artist-rels+recording-level-rels+work-rels+work-level-rels";

pub struct MusicBrainzClient<'a> {
    http: &'a dyn HttpTransport,
}

impl<'a> MusicBrainzClient<'a> {
    pub fn new(http: &'a dyn HttpTransport) -> Self {
        Self { http }
    }

    pub fn lookup_recording_releases(
        &self,
        recording_mbid: &str,
    ) -> Result<Vec<String>, ProviderError> {
        let url = format!("{MB_BASE}/recording/{recording_mbid}?inc=releases&fmt=json");
        let resp = self.http.get(&url)?;
        if resp.status == 404 {
            return Ok(Vec::new());
        }
        if resp.status != 200 {
            return Err(ProviderError::Http {
                url,
                message: format!("HTTP {}", resp.status),
            });
        }
        let parsed: MbRecordingLookup =
            serde_json::from_slice(&resp.body).map_err(|e| ProviderError::Parse {
                provider: "musicbrainz",
                message: e.to_string(),
            })?;
        Ok(parsed.releases.into_iter().map(|r| r.id).collect())
    }
}

impl MetadataProvider for MusicBrainzClient<'_> {
    fn name(&self) -> &'static str {
        "musicbrainz"
    }

    fn lookup_release(&self, mbid: &str) -> Result<Option<CatalogRelease>, ProviderError> {
        let url = format!("{MB_BASE}/release/{mbid}?inc={RELEASE_INC}&fmt=json");
        let resp = self.http.get(&url)?;
        if resp.status == 404 {
            return Ok(None);
        }
        if resp.status != 200 {
            return Err(ProviderError::Http {
                url,
                message: format!("HTTP {}", resp.status),
            });
        }
        let raw: MbRelease =
            serde_json::from_slice(&resp.body).map_err(|e| ProviderError::Parse {
                provider: "musicbrainz",
                message: e.to_string(),
            })?;
        Ok(Some(convert_release(raw)))
    }

    fn search_releases(
        &self,
        album: Option<&str>,
        artist: Option<&str>,
        track_count: Option<usize>,
    ) -> Result<Vec<String>, ProviderError> {
        let mut clauses = Vec::new();
        if let Some(a) = album.map(str::trim).filter(|s| !s.is_empty()) {
            clauses.push(format!("release:\"{}\"", escape_lucene(a)));
        }
        if let Some(ar) = artist.map(str::trim).filter(|s| !s.is_empty())
            && !ar.eq_ignore_ascii_case("various artists")
            && !ar.eq_ignore_ascii_case("unknown artist")
        {
            clauses.push(format!("artist:\"{}\"", escape_lucene(ar)));
        }
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(n) = track_count
            && n > 0
        {
            clauses.push(format!("tracks:{n}"));
        }

        let query = clauses.join(" AND ");
        let url = format!(
            "{MB_BASE}/release/?query={}&limit=5&fmt=json",
            percent_encode(&query)
        );
        let resp = self.http.get(&url)?;
        if resp.status == 404 {
            return Ok(Vec::new());
        }
        if resp.status != 200 {
            return Err(ProviderError::Http {
                url,
                message: format!("HTTP {}", resp.status),
            });
        }
        let parsed: MbReleaseSearch =
            serde_json::from_slice(&resp.body).map_err(|e| ProviderError::Parse {
                provider: "musicbrainz",
                message: e.to_string(),
            })?;
        Ok(parsed.releases.into_iter().map(|r| r.id).collect())
    }
}

fn convert_release(raw: MbRelease) -> CatalogRelease {
    let (album_artist, album_artists, mb_album_artist_ids) =
        parse_artist_credit(&raw.artist_credit);
    let release_date = raw.date.as_deref().and_then(normalize_iso_date);
    let year = release_date
        .as_deref()
        .and_then(parse_year_prefix)
        .or_else(|| raw.date.as_deref().and_then(parse_year_prefix));
    let raw_orig_date = raw
        .release_group
        .as_ref()
        .and_then(|rg| rg.first_release_date.as_deref());
    let original_release_date = raw_orig_date
        .and_then(normalize_iso_date)
        .or_else(|| release_date.clone());
    let original_year = original_release_date
        .as_deref()
        .and_then(parse_year_prefix)
        .or_else(|| raw_orig_date.and_then(parse_year_prefix))
        .or(year);
    let mb_release_group_id = raw.release_group.as_ref().map(|rg| rg.id.clone());
    let idiom_hint = raw.release_group.as_ref().and_then(infer_mb_idiom);

    let (label, catalog_number) = raw
        .label_info
        .into_iter()
        .find(|li| li.label.is_some() || li.catalog_number.is_some())
        .map(|li| (li.label.map(|l| l.name), li.catalog_number))
        .unwrap_or((None, None));

    let disc_total = raw.media.len().max(1) as u32;
    let mut tracks = Vec::new();
    for (media_idx, medium) in raw.media.into_iter().enumerate() {
        let disc_number = medium.position.unwrap_or((media_idx + 1) as u32);
        let track_total = medium.tracks.len() as u32;
        for (trk_idx, t) in medium.tracks.into_iter().enumerate() {
            let track_number = t
                .position
                .or_else(|| t.number.as_deref().and_then(|n| n.parse::<u32>().ok()))
                .unwrap_or((trk_idx + 1) as u32);
            let rec = t.recording;
            let credit_src = if !t.artist_credit.is_empty() {
                &t.artist_credit
            } else if let Some(ref r) = rec {
                &r.artist_credit
            } else {
                &raw.artist_credit
            };
            let (artist, artists, mb_artist_ids) = parse_artist_credit(credit_src);

            let (mb_recording_id, isrc, work, mb_work_id, work_composer, credits) = match rec {
                Some(r) => {
                    let isrc = r.isrcs.into_iter().next();
                    let (work, mb_work_id, work_composer, credits) =
                        extract_recording_relations(&r.relations);
                    (Some(r.id), isrc, work, mb_work_id, work_composer, credits)
                }
                None => (None, None, None, None, None, Vec::new()),
            };

            tracks.push(CatalogTrack {
                disc_number,
                disc_total,
                track_number,
                track_total,
                title: t.title,
                artist: if artist.is_empty() {
                    album_artist.clone()
                } else {
                    artist
                },
                artists,
                mb_artist_ids,
                length_ms: t.length,
                mb_recording_id,
                mb_track_id: Some(t.id),
                work,
                mb_work_id,
                work_composer,
                isrc,
                credits,
            });
        }
    }

    CatalogRelease {
        mb_release_id: raw.id,
        mb_release_group_id,
        title: raw.title,
        album_artist: if album_artist.is_empty() {
            "Unknown Artist".to_string()
        } else {
            album_artist
        },
        album_artists,
        mb_album_artist_ids,
        year,
        release_date,
        original_year,
        original_release_date,
        label,
        catalog_number,
        country: raw.country,
        idiom_hint,
        tracks,
        source: ProvenanceSource::MusicBrainz,
    }
}

fn parse_artist_credit(credits: &[MbArtistCredit]) -> (String, Vec<String>, Vec<String>) {
    let mut display = String::new();
    let mut names = Vec::new();
    let mut mbids = Vec::new();
    for c in credits {
        let shown = c
            .name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| c.artist.as_ref().map(|a| a.name.as_str()))
            .unwrap_or("");
        display.push_str(shown);
        if let Some(jp) = &c.joinphrase {
            display.push_str(jp);
        }
        if let Some(a) = &c.artist {
            names.push(a.name.clone());
            mbids.push(a.id.clone());
        } else if !shown.is_empty() {
            names.push(shown.to_string());
        }
    }
    (display.trim().to_string(), names, mbids)
}

fn extract_recording_relations(
    relations: &[MbRelation],
) -> (Option<String>, Option<String>, Option<String>, Vec<Credit>) {
    let mut work = None;
    let mut mb_work_id = None;
    let mut work_composers: Vec<Credit> = Vec::new();
    let mut work_composer_keys: HashSet<String> = HashSet::new();
    let mut recording_composers: Vec<Credit> = Vec::new();
    let mut recording_composer_keys: HashSet<String> = HashSet::new();
    let mut credits = Vec::new();

    for rel in relations {
        let rel_type = rel.rel_type.to_ascii_lowercase();
        if rel_type == "performance"
            && let Some(w) = &rel.work
        {
            if work.is_none() {
                work = Some(w.title.clone());
                mb_work_id = Some(w.id.clone());
            }
            for wrel in &w.relations {
                let wt = wrel.rel_type.to_ascii_lowercase();
                if let Some(artist) = &wrel.artist {
                    if wt == "composer" {
                        if work_composer_keys.insert(name_key(&artist.name)) {
                            work_composers.push(Credit {
                                name: artist.name.clone(),
                                role: CreditRole::Composer,
                                instrument: None,
                                mb_artist_id: Some(artist.id.clone()),
                            });
                        }
                    } else if wt == "lyricist" {
                        credits.push(Credit {
                            name: artist.name.clone(),
                            role: CreditRole::Lyricist,
                            instrument: None,
                            mb_artist_id: Some(artist.id.clone()),
                        });
                    }
                }
            }
            continue;
        }

        let Some(artist) = &rel.artist else {
            continue;
        };
        let role = match rel_type.as_str() {
            "composer" => {
                if recording_composer_keys.insert(name_key(&artist.name)) {
                    recording_composers.push(Credit {
                        name: artist.name.clone(),
                        role: CreditRole::Composer,
                        instrument: None,
                        mb_artist_id: Some(artist.id.clone()),
                    });
                }
                continue;
            }
            "lyricist" => CreditRole::Lyricist,
            "arranger" | "orchestrator" => CreditRole::Arranger,
            "conductor" => CreditRole::Conductor,
            "instrument" | "vocal" | "performer" => CreditRole::Performer,
            "producer" => CreditRole::Producer,
            "engineer" | "recording" | "mastering" => CreditRole::Engineer,
            "mix" => CreditRole::Mixer,
            _ => continue,
        };
        let instrument = if role == CreditRole::Performer {
            let attrs: Vec<&str> = rel.attributes.iter().map(String::as_str).collect();
            if !attrs.is_empty() {
                Some(attrs.join(", "))
            } else if rel_type == "vocal" {
                Some("vocals".to_string())
            } else {
                None
            }
        } else {
            None
        };
        credits.push(Credit {
            name: artist.name.clone(),
            role,
            instrument,
            mb_artist_id: Some(artist.id.clone()),
        });
    }

    let work_composer = (!work_composers.is_empty()).then(|| {
        work_composers
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join("; ")
    });
    if recording_composers.is_empty() {
        credits.extend(work_composers);
    } else {
        credits.extend(recording_composers);
    }

    (work, mb_work_id, work_composer, credits)
}

fn infer_mb_idiom(rg: &MbReleaseGroup) -> Option<Idiom> {
    for sec in &rg.secondary_types {
        match sec.to_ascii_lowercase().as_str() {
            "soundtrack" => return Some(Idiom::Score),
            "compilation" => return Some(Idiom::Compilation),
            "live" => return Some(Idiom::Live),
            "spokenword" | "audiobook" | "audio drama" => return Some(Idiom::Spoken),
            _ => {}
        }
    }
    match rg
        .primary_type
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("single") => Some(Idiom::Single),
        Some("album") | Some("ep") => Some(Idiom::Album),
        _ => None,
    }
}

fn escape_lucene(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(
            ch,
            '+' | '-'
                | '&'
                | '|'
                | '!'
                | '('
                | ')'
                | '{'
                | '}'
                | '['
                | ']'
                | '^'
                | '"'
                | '~'
                | '*'
                | '?'
                | ':'
                | '\\'
                | '/'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[derive(Debug, Deserialize)]
struct MbReleaseSearch {
    #[serde(default)]
    releases: Vec<MbReleaseRef>,
}

#[derive(Debug, Deserialize)]
struct MbRecordingLookup {
    #[serde(default)]
    releases: Vec<MbReleaseRef>,
}

#[derive(Debug, Deserialize)]
struct MbReleaseRef {
    id: String,
}

#[derive(Debug, Deserialize)]
struct MbRelease {
    id: String,
    title: String,
    date: Option<String>,
    country: Option<String>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(rename = "release-group")]
    release_group: Option<MbReleaseGroup>,
    #[serde(default, rename = "label-info")]
    label_info: Vec<MbLabelInfo>,
    #[serde(default)]
    media: Vec<MbMedium>,
}

#[derive(Debug, Deserialize)]
struct MbReleaseGroup {
    id: String,
    #[serde(rename = "primary-type")]
    primary_type: Option<String>,
    #[serde(default, rename = "secondary-types")]
    secondary_types: Vec<String>,
    #[serde(rename = "first-release-date")]
    first_release_date: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MbLabelInfo {
    #[serde(rename = "catalog-number")]
    catalog_number: Option<String>,
    label: Option<MbNamed>,
}

#[derive(Debug, Deserialize)]
struct MbNamed {
    name: String,
}

#[derive(Debug, Deserialize)]
struct MbArtistCredit {
    name: Option<String>,
    joinphrase: Option<String>,
    artist: Option<MbArtist>,
}

#[derive(Debug, Deserialize)]
struct MbArtist {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct MbMedium {
    position: Option<u32>,
    #[serde(default)]
    tracks: Vec<MbTrack>,
}

#[derive(Debug, Deserialize)]
struct MbTrack {
    id: String,
    number: Option<String>,
    position: Option<u32>,
    title: String,
    length: Option<u64>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    recording: Option<MbRecording>,
}

#[derive(Debug, Deserialize)]
struct MbRecording {
    id: String,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    isrcs: Vec<String>,
    #[serde(default)]
    relations: Vec<MbRelation>,
}

#[derive(Debug, Deserialize)]
struct MbRelation {
    #[serde(rename = "type")]
    rel_type: String,
    #[serde(default)]
    attributes: Vec<String>,
    artist: Option<MbArtist>,
    work: Option<MbWork>,
}

#[derive(Debug, Deserialize)]
struct MbWork {
    id: String,
    title: String,
    #[serde(default)]
    relations: Vec<MbWorkRelation>,
}

#[derive(Debug, Deserialize)]
struct MbWorkRelation {
    #[serde(rename = "type")]
    rel_type: String,
    artist: Option<MbArtist>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::HttpResponse;
    use std::collections::HashMap;

    struct MockHttp(HashMap<String, HttpResponse>);

    impl HttpTransport for MockHttp {
        fn get(&self, url: &str) -> Result<HttpResponse, ProviderError> {
            Ok(self.0.get(url).cloned().unwrap_or(HttpResponse {
                status: 404,
                content_type: None,
                body: Vec::new(),
            }))
        }
    }

    #[test]
    fn parses_musicbrainz_release_with_works_and_performer_instruments() {
        let mbid = "11111111-1111-1111-1111-111111111111";
        let url = format!("{MB_BASE}/release/{mbid}?inc={RELEASE_INC}&fmt=json");
        let body = r#"{
            "id": "11111111-1111-1111-1111-111111111111",
            "title": "Tyranny Official Soundtrack",
            "date": "2016-11-10",
            "country": "XW",
            "artist-credit": [{"name": "Justin E. Bell", "artist": {"id": "a1", "name": "Justin E. Bell"}}],
            "release-group": {
                "id": "rg1",
                "primary-type": "Album",
                "secondary-types": ["Soundtrack"],
                "first-release-date": "2016-11-10"
            },
            "label-info": [{"catalog-number": "OBS-01", "label": {"name": "Obsidian"}}],
            "media": [{
                "position": 1,
                "tracks": [{
                    "id": "t1",
                    "position": 1,
                    "title": "Terratus",
                    "length": 185000,
                    "recording": {
                        "id": "rec1",
                        "relations": [
                            {"type": "vocal", "attributes": ["lead vocals"], "artist": {"id": "a2", "name": "Joanne Hogg"}},
                            {"type": "performance", "work": {
                                "id": "w1",
                                "title": "Kyros Theme",
                                "relations": [{"type": "composer", "artist": {"id": "a1", "name": "Justin E. Bell"}}]
                            }}
                        ]
                    }
                }]
            }]
        }"#;

        let mut map = HashMap::new();
        map.insert(
            url,
            HttpResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: body.as_bytes().to_vec(),
            },
        );
        let http = MockHttp(map);
        let mb = MusicBrainzClient::new(&http);
        let rel = mb.lookup_release(mbid).unwrap().unwrap();

        assert_eq!(rel.title, "Tyranny Official Soundtrack");
        assert_eq!(rel.idiom_hint, Some(Idiom::Score));
        assert_eq!(rel.year, Some(2016));
        assert_eq!(rel.release_date.as_deref(), Some("2016-11-10"));
        assert_eq!(rel.original_year, Some(2016));
        assert_eq!(rel.original_release_date.as_deref(), Some("2016-11-10"));
        assert_eq!(rel.label.as_deref(), Some("Obsidian"));
        assert_eq!(rel.tracks.len(), 1);
        assert_eq!(rel.tracks[0].work.as_deref(), Some("Kyros Theme"));
        assert_eq!(
            rel.tracks[0].work_composer.as_deref(),
            Some("Justin E. Bell")
        );
        assert!(rel.tracks[0].credits.iter().any(|c| {
            c.role == CreditRole::Performer
                && c.name == "Joanne Hogg"
                && c.instrument.as_deref() == Some("lead vocals")
        }));
    }

    #[test]
    fn preserves_co_composers_and_separates_recording_vs_work_composer() {
        let mbid = "22222222-2222-2222-2222-222222222222";
        let url = format!("{MB_BASE}/release/{mbid}?inc={RELEASE_INC}&fmt=json");
        let body = r#"{
            "id": "22222222-2222-2222-2222-222222222222",
            "title": "Transcriptions",
            "date": "2020-05",
            "artist-credit": [{"name": "Ensemble", "artist": {"id": "a0", "name": "Ensemble"}}],
            "release-group": {
                "id": "rg2",
                "primary-type": "Album",
                "first-release-date": "1968-10-15"
            },
            "media": [{
                "position": 1,
                "tracks": [
                    {
                        "id": "t1",
                        "position": 1,
                        "title": "Co-Composed Track",
                        "recording": {
                            "id": "rec1",
                            "relations": [
                                {"type": "performance", "work": {
                                    "id": "w1",
                                    "title": "Joint Work",
                                    "relations": [
                                        {"type": "composer", "artist": {"id": "c1", "name": "John Lennon"}},
                                        {"type": "composer", "artist": {"id": "c2", "name": "Paul McCartney"}}
                                    ]
                                }}
                            ]
                        }
                    },
                    {
                        "id": "t2",
                        "position": 2,
                        "title": "Switched-On Bach",
                        "recording": {
                            "id": "rec2",
                            "relations": [
                                {"type": "composer", "artist": {"id": "c3", "name": "Wendy Carlos"}},
                                {"type": "performance", "work": {
                                    "id": "w2",
                                    "title": "Brandenburg Concerto No. 3",
                                    "relations": [
                                        {"type": "composer", "artist": {"id": "c4", "name": "Johann Sebastian Bach"}}
                                    ]
                                }}
                            ]
                        }
                    }
                ]
            }]
        }"#;

        let mut map = HashMap::new();
        map.insert(
            url,
            HttpResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: body.as_bytes().to_vec(),
            },
        );
        let http = MockHttp(map);
        let mb = MusicBrainzClient::new(&http);
        let rel = mb.lookup_release(mbid).unwrap().unwrap();

        assert_eq!(rel.year, Some(2020));
        assert_eq!(rel.release_date.as_deref(), Some("2020-05"));
        assert_eq!(rel.original_year, Some(1968));
        assert_eq!(rel.original_release_date.as_deref(), Some("1968-10-15"));

        // Track 1: both co-composers preserved on both credits and work_composer.
        let t1_composers: Vec<&str> = rel.tracks[0]
            .credits
            .iter()
            .filter(|c| c.role == CreditRole::Composer)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(t1_composers, vec!["John Lennon", "Paul McCartney"]);
        assert_eq!(
            rel.tracks[0].work_composer.as_deref(),
            Some("John Lennon; Paul McCartney")
        );

        // Track 2: recording-level composer stays on COMPOSER; work composer stays distinct.
        let t2_composers: Vec<&str> = rel.tracks[1]
            .credits
            .iter()
            .filter(|c| c.role == CreditRole::Composer)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(t2_composers, vec!["Wendy Carlos"]);
        assert_eq!(
            rel.tracks[1].work_composer.as_deref(),
            Some("Johann Sebastian Bach")
        );
    }
}
