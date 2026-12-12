use crate::provider::{CoverArt, HttpTransport, ProviderError};

const CAA_BASE: &str = "https://coverartarchive.org/release";

pub struct CoverArtClient<'a> {
    http: &'a dyn HttpTransport,
}

impl<'a> CoverArtClient<'a> {
    pub fn new(http: &'a dyn HttpTransport) -> Self {
        Self { http }
    }

    /// Fetches the front cover image for a MusicBrainz release (prefers 1200 px, falls back to original).
    pub fn fetch_front(&self, release_mbid: &str) -> Result<Option<CoverArt>, ProviderError> {
        let candidates = [
            format!("{CAA_BASE}/{release_mbid}/front-1200"),
            format!("{CAA_BASE}/{release_mbid}/front"),
        ];
        for url in candidates {
            let resp = self.http.get(&url)?;
            if resp.status == 404 {
                continue;
            }
            if resp.status != 200 {
                return Err(ProviderError::Http {
                    url,
                    message: format!("HTTP {}", resp.status),
                });
            }
            if let Some(mime_type) = detect_image_mime(&resp.body) {
                return Ok(Some(CoverArt {
                    bytes: resp.body,
                    mime_type: mime_type.to_string(),
                }));
            }
        }
        Ok(None)
    }
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else {
        None
    }
}
