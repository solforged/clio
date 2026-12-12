//! Cover art: image files under the library root, sent to Tern as blobs the first time they are
//! wanted and never again.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

/// A bigger file is not worth sending: a phone link carries it whole, and Tern would decode it only
/// to draw it a few dozen pixels wide.
const MAX_COVER_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Cover {
    Blob(String),
    /// Missing, too big, not a picture Tern draws, or refused: not asked for again.
    Unavailable,
}

pub struct Covers {
    root: PathBuf,
    /// Whether the terminal draws images at all.
    enabled: bool,
    by_rel: HashMap<String, Cover>,
}

impl Covers {
    pub fn new(root: PathBuf, enabled: bool) -> Self {
        Self {
            root,
            enabled,
            by_rel: HashMap::new(),
        }
    }

    /// No covers: for a surface without images, and for views built outside Tern.
    pub fn none() -> Self {
        Self::new(PathBuf::new(), false)
    }

    /// The blob to draw for a release's `art_path`, once [`ensure`](Self::ensure) has seen it.
    /// A lookup only, so a view can call it freely.
    pub fn blob(&self, art_rel: &str) -> Option<&str> {
        match self.by_rel.get(art_rel)? {
            Cover::Blob(id) => Some(id),
            Cover::Unavailable => None,
        }
    }

    /// Loads `art_rel` (relative to the library root, as MPRIS resolves it) the first time it is
    /// asked for and hands its bytes to `send`, which returns the blob id.
    pub fn ensure(
        &mut self,
        art_rel: &str,
        send: impl FnOnce(Vec<u8>, &'static str) -> Option<String>,
    ) {
        if !self.enabled || self.by_rel.contains_key(art_rel) {
            return;
        }
        let cover = self
            .read(art_rel)
            .and_then(|(bytes, mime)| send(bytes, mime))
            .map_or(Cover::Unavailable, Cover::Blob);
        self.by_rel.insert(art_rel.to_string(), cover);
    }

    fn read(&self, art_rel: &str) -> Option<(Vec<u8>, &'static str)> {
        let path = self.root.join(art_rel);
        let mime = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            _ => return None,
        };
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_COVER_BYTES {
            return None;
        }
        Some((fs::read(&path).ok()?, mime))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell as Calls;

    #[test]
    fn a_cover_is_sent_once_and_what_cannot_be_shown_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("front.png"), b"png bytes").unwrap();
        fs::write(dir.path().join("notes.txt"), b"not a picture").unwrap();
        let big = fs::File::create(dir.path().join("huge.jpg")).unwrap();
        big.set_len(MAX_COVER_BYTES + 1).unwrap();

        let mut covers = Covers::new(dir.path().to_path_buf(), true);
        let sent = Calls::new(0);
        let send = |bytes: Vec<u8>, mime: &'static str| {
            sent.set(sent.get() + 1);
            assert_eq!((bytes.as_slice(), mime), (&b"png bytes"[..], "image/png"));
            Some("blob-1".to_string())
        };
        covers.ensure("front.png", send);
        covers.ensure("front.png", |_, _| panic!("sent twice"));
        assert_eq!((covers.blob("front.png"), sent.get()), (Some("blob-1"), 1));

        for skipped in ["huge.jpg", "notes.txt", "gone.png"] {
            covers.ensure(skipped, |_, _| panic!("{skipped} must not be sent"));
            assert_eq!(covers.blob(skipped), None);
        }

        let mut off = Covers::new(dir.path().to_path_buf(), false);
        off.ensure("front.png", |_, _| panic!("images are not drawn here"));
        assert_eq!(off.blob("front.png"), None);
    }
}
