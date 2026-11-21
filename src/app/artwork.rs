//! Artwork for the selected track, loaded off the browser's input loop.

use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::mpsc::{self, Receiver, Sender},
    thread,
};

use lofty::{config::ParseOptions, picture::PictureType, prelude::TaggedFileExt, probe::Probe};
use tern_sdk::{Session, Waker, wire::MAX_BLOB};

use crate::library::Track;

struct Image {
    bytes: Vec<u8>,
    mime: &'static str,
}

/// The selection and the TSP blob uploaded for it. Only the latest request
/// can supply the displayed image, even when a selection is revisited.
pub(super) struct Preview {
    selected: Option<i64>,
    revision: u64,
    blob: Option<String>,
    request: Sender<(u64, String)>,
    ready: Receiver<(u64, Option<Image>)>,
}

impl Preview {
    pub(super) fn new(waker: Waker) -> Self {
        let (request, pending) = mpsc::channel::<(u64, String)>();
        let (finished, ready) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(first) = pending.recv() {
                let (revision, path) = pending.try_iter().last().unwrap_or(first);
                if finished.send((revision, local(Path::new(&path)))).is_err() {
                    break;
                }
                waker.wake();
            }
        });
        Self {
            selected: None,
            revision: 0,
            blob: None,
            request,
            ready,
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.selected = None;
        self.revision += 1;
        self.blob = None;
    }

    pub(super) fn refresh<M>(
        &mut self,
        track: Option<&Track>,
        session: &mut Session<M>,
    ) -> Result<Option<&str>, tern_sdk::Error> {
        let track = track.filter(|track| track.remote_id.is_none());
        if self.selected != track.map(|track| track.id) {
            self.invalidate();
            if let Some(track) = track {
                self.selected = Some(track.id);
                let _ = self.request.send((self.revision, track.path.clone()));
            }
        }
        if let Some((_, image)) = self.ready.try_iter().find(|(rev, _)| *rev == self.revision) {
            self.blob = image
                .map(|image| session.blob(image.bytes, Some(image.mime)))
                .transpose()?;
        }
        Ok(self.blob.as_deref())
    }
}

fn local(path: &Path) -> Option<Image> {
    embedded(path).or_else(|| {
        let mut sibling = path.to_path_buf();
        [
            "cover.jpg",
            "cover.jpeg",
            "cover.png",
            "folder.jpg",
            "folder.jpeg",
            "folder.png",
            "front.jpg",
            "front.jpeg",
            "front.png",
        ]
        .into_iter()
        .find_map(|name| {
            sibling.set_file_name(name);
            sidecar(&sibling)
        })
    })
}

fn embedded(path: &Path) -> Option<Image> {
    let mut tagged = Probe::open(path)
        .ok()?
        .options(ParseOptions::new().read_properties(false))
        .read()
        .ok()?;
    let primary = tagged.primary_tag_type();
    let (tag, index, mime, _) = tagged
        .tags()
        .iter()
        .flat_map(|tag| {
            let kind = tag.tag_type();
            tag.pictures()
                .iter()
                .enumerate()
                .filter_map(move |(index, picture)| {
                    let mime = image_mime(picture.data())?;
                    let priority = (
                        picture.pic_type() != PictureType::CoverFront,
                        kind != primary,
                    );
                    Some((kind, index, mime, priority))
                })
        })
        .min_by_key(|&(_, _, _, priority)| priority)?;
    let bytes = tagged.tag_mut(tag)?.remove_picture(index).into_data();
    Some(Image { bytes, mime })
}

fn sidecar(path: &Path) -> Option<Image> {
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BLOB as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    File::open(path)
        .ok()?
        .take(MAX_BLOB as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let mime = image_mime(&bytes)?;
    Some(Image { bytes, mime })
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() > MAX_BLOB {
        None
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else {
        None
    }
}
