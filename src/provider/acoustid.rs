use crate::provider::{HttpTransport, ProviderError, percent_encode};
use serde::{Deserialize, Serialize};

const ACOUSTID_BASE: &str = "https://api.acoustid.org/v2/lookup";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcoustIdHit {
    pub acoustid_id: String,
    pub score: f64,
    pub recording_ids: Vec<String>,
    pub release_ids: Vec<String>,
}

pub struct AcoustIdClient<'a> {
    http: &'a dyn HttpTransport,
}

impl<'a> AcoustIdClient<'a> {
    pub fn new(http: &'a dyn HttpTransport) -> Self {
        Self { http }
    }

    pub fn lookup(
        &self,
        api_key: &str,
        duration_secs: u32,
        fingerprint_b64: &str,
    ) -> Result<Vec<AcoustIdHit>, ProviderError> {
        let url = format!(
            "{ACOUSTID_BASE}?client={}&meta=recordings+releaseids&duration={duration_secs}&fingerprint={}",
            percent_encode(api_key),
            percent_encode(fingerprint_b64),
        );
        let resp = self.http.get(&url)?;
        if resp.status != 200 {
            return Err(ProviderError::Http {
                url,
                message: format!("HTTP {}", resp.status),
            });
        }
        let parsed: AcoustIdResponse =
            serde_json::from_slice(&resp.body).map_err(|e| ProviderError::Parse {
                provider: "acoustid",
                message: e.to_string(),
            })?;
        if parsed.status != "ok" {
            return Err(ProviderError::Parse {
                provider: "acoustid",
                message: format!("API returned status `{}`", parsed.status),
            });
        }

        let mut hits = Vec::new();
        for res in parsed.results {
            if res.score < 0.5 {
                continue;
            }
            let mut recording_ids = Vec::new();
            let mut release_ids = Vec::new();
            for rec in res.recordings {
                recording_ids.push(rec.id);
                for rel in rec.releases {
                    if !release_ids.contains(&rel.id) {
                        release_ids.push(rel.id);
                    }
                }
            }
            hits.push(AcoustIdHit {
                acoustid_id: res.id,
                score: res.score,
                recording_ids,
                release_ids,
            });
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        Ok(hits)
    }
}

#[derive(Debug, Deserialize)]
struct AcoustIdResponse {
    status: String,
    #[serde(default)]
    results: Vec<AcoustIdResult>,
}

#[derive(Debug, Deserialize)]
struct AcoustIdResult {
    id: String,
    score: f64,
    #[serde(default)]
    recordings: Vec<AcoustIdRecording>,
}

#[derive(Debug, Deserialize)]
struct AcoustIdRecording {
    id: String,
    #[serde(default)]
    releases: Vec<AcoustIdRelease>,
}

#[derive(Debug, Deserialize)]
struct AcoustIdRelease {
    id: String,
}
