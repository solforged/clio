use crate::daemon::{
    DaemonEvent, DaemonRequest, PlaybackSnapshot, PlaybackStatusKind, unix_now_ms,
};
use crate::player::queue::RepeatMode;
use mpris_server::zbus::{Result as ZbusResult, fdo};
use mpris_server::{
    LoopStatus, Metadata, PlaybackRate, PlaybackStatus, PlayerInterface, Property, RootInterface,
    Server, Time, TrackId, Volume,
};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::{broadcast, mpsc};

struct ClioMpris {
    snapshot: Arc<RwLock<PlaybackSnapshot>>,
    library_root: PathBuf,
    cmd_tx: mpsc::UnboundedSender<DaemonRequest>,
}

impl ClioMpris {
    fn snap(&self) -> PlaybackSnapshot {
        self.snapshot.read().map(|g| g.clone()).unwrap_or_default()
    }
}

impl RootInterface for ClioMpris {
    async fn raise(&self) -> fdo::Result<()> {
        Ok(())
    }

    async fn quit(&self) -> fdo::Result<()> {
        let _ = self.cmd_tx.send(DaemonRequest::Shutdown);
        Ok(())
    }

    async fn can_quit(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn set_fullscreen(&self, _fullscreen: bool) -> ZbusResult<()> {
        Ok(())
    }

    async fn can_set_fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn can_raise(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn has_track_list(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn identity(&self) -> fdo::Result<String> {
        Ok("Clio".to_string())
    }

    async fn desktop_entry(&self) -> fdo::Result<String> {
        Ok("clio".to_string())
    }

    async fn supported_uri_schemes(&self) -> fdo::Result<Vec<String>> {
        Ok(vec!["file".to_string()])
    }

    async fn supported_mime_types(&self) -> fdo::Result<Vec<String>> {
        Ok(vec![
            "audio/flac".to_string(),
            "audio/mpeg".to_string(),
            "audio/mp4".to_string(),
            "audio/ogg".to_string(),
            "audio/opus".to_string(),
            "audio/wav".to_string(),
        ])
    }
}

impl PlayerInterface for ClioMpris {
    async fn next(&self) -> fdo::Result<()> {
        let _ = self.cmd_tx.send(DaemonRequest::Next);
        Ok(())
    }

    async fn previous(&self) -> fdo::Result<()> {
        let _ = self.cmd_tx.send(DaemonRequest::Prev);
        Ok(())
    }

    async fn pause(&self) -> fdo::Result<()> {
        if self.snap().state == PlaybackStatusKind::Playing {
            let _ = self.cmd_tx.send(DaemonRequest::Pause);
        }
        Ok(())
    }

    async fn play_pause(&self) -> fdo::Result<()> {
        let _ = self.cmd_tx.send(DaemonRequest::Pause);
        Ok(())
    }

    async fn stop(&self) -> fdo::Result<()> {
        let _ = self.cmd_tx.send(DaemonRequest::Stop);
        Ok(())
    }

    async fn play(&self) -> fdo::Result<()> {
        let _ = self.cmd_tx.send(DaemonRequest::Resume);
        Ok(())
    }

    async fn seek(&self, offset: Time) -> fdo::Result<()> {
        let _ = self.cmd_tx.send(DaemonRequest::SeekRelative {
            delta_ms: offset.as_millis(),
        });
        Ok(())
    }

    async fn set_position(&self, _track_id: TrackId, position: Time) -> fdo::Result<()> {
        let pos_ms = position.as_millis().max(0) as u64;
        let _ = self.cmd_tx.send(DaemonRequest::Seek {
            position_ms: pos_ms,
        });
        Ok(())
    }

    async fn open_uri(&self, _uri: String) -> fdo::Result<()> {
        Ok(())
    }

    async fn playback_status(&self) -> fdo::Result<PlaybackStatus> {
        Ok(to_mpris_status(self.snap().state))
    }

    async fn loop_status(&self) -> fdo::Result<LoopStatus> {
        Ok(to_mpris_loop(self.snap().repeat))
    }

    async fn set_loop_status(&self, loop_status: LoopStatus) -> ZbusResult<()> {
        let mode = match loop_status {
            LoopStatus::None => RepeatMode::Off,
            LoopStatus::Track => RepeatMode::One,
            LoopStatus::Playlist => RepeatMode::All,
        };
        let _ = self.cmd_tx.send(DaemonRequest::SetRepeat { mode });
        Ok(())
    }

    async fn rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn set_rate(&self, _rate: PlaybackRate) -> ZbusResult<()> {
        Ok(())
    }

    async fn shuffle(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn set_shuffle(&self, shuffle: bool) -> ZbusResult<()> {
        if shuffle {
            let _ = self.cmd_tx.send(DaemonRequest::Shuffle);
        }
        Ok(())
    }

    async fn metadata(&self) -> fdo::Result<Metadata> {
        Ok(build_metadata(&self.snap(), &self.library_root))
    }

    async fn volume(&self) -> fdo::Result<Volume> {
        Ok(self.snap().volume)
    }

    async fn set_volume(&self, volume: Volume) -> ZbusResult<()> {
        let _ = self.cmd_tx.send(DaemonRequest::SetVolume { volume });
        Ok(())
    }

    async fn position(&self) -> fdo::Result<Time> {
        let pos_ms = self.snap().extrapolated_position_ms(unix_now_ms());
        Ok(Time::from_millis(pos_ms as i64))
    }

    async fn minimum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn maximum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn can_go_next(&self) -> fdo::Result<bool> {
        Ok(self.snap().queue_len > 0)
    }

    async fn can_go_previous(&self) -> fdo::Result<bool> {
        Ok(self.snap().queue_len > 0)
    }

    async fn can_play(&self) -> fdo::Result<bool> {
        Ok(self.snap().queue_len > 0)
    }

    async fn can_pause(&self) -> fdo::Result<bool> {
        Ok(self.snap().queue_len > 0)
    }

    async fn can_seek(&self) -> fdo::Result<bool> {
        Ok(self.snap().current.is_some())
    }

    async fn can_control(&self) -> fdo::Result<bool> {
        Ok(true)
    }
}

pub async fn run_mpris_bridge(
    snapshot: Arc<RwLock<PlaybackSnapshot>>,
    library_root: PathBuf,
    cmd_tx: mpsc::UnboundedSender<DaemonRequest>,
    mut event_rx: broadcast::Receiver<DaemonEvent>,
) {
    let bridge = ClioMpris {
        snapshot,
        library_root: library_root.clone(),
        cmd_tx,
    };

    let Ok(server) = Server::new("io.solforged.clio", bridge).await else {
        // Session D-Bus is absent (e.g. headless SSH or test harness); run without MPRIS.
        return;
    };

    loop {
        match event_rx.recv().await {
            Ok(DaemonEvent::State { snapshot }) => {
                let props = [
                    Property::PlaybackStatus(to_mpris_status(snapshot.state)),
                    Property::LoopStatus(to_mpris_loop(snapshot.repeat)),
                    Property::Metadata(build_metadata(&snapshot, &library_root)),
                    Property::Volume(snapshot.volume),
                    Property::CanGoNext(snapshot.queue_len > 0),
                    Property::CanGoPrevious(snapshot.queue_len > 0),
                    Property::CanPlay(snapshot.queue_len > 0),
                    Property::CanPause(snapshot.queue_len > 0),
                    Property::CanSeek(snapshot.current.is_some()),
                ];
                let _ = server.properties_changed(props).await;
            }
            Ok(DaemonEvent::QueueChanged { .. } | DaemonEvent::Error { .. }) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

fn to_mpris_status(state: PlaybackStatusKind) -> PlaybackStatus {
    match state {
        PlaybackStatusKind::Playing => PlaybackStatus::Playing,
        PlaybackStatusKind::Paused => PlaybackStatus::Paused,
        PlaybackStatusKind::Stopped => PlaybackStatus::Stopped,
    }
}

fn to_mpris_loop(mode: RepeatMode) -> LoopStatus {
    match mode {
        RepeatMode::Off => LoopStatus::None,
        RepeatMode::All => LoopStatus::Playlist,
        RepeatMode::One => LoopStatus::Track,
    }
}

fn build_metadata(snapshot: &PlaybackSnapshot, library_root: &std::path::Path) -> Metadata {
    let Some(track) = &snapshot.current else {
        return Metadata::new();
    };
    let mut builder = Metadata::builder()
        .title(&track.title)
        .artist([track.artist.as_str()])
        .album(&track.album)
        .album_artist([track.album_artist.as_str()])
        .length(Time::from_millis(track.length_ms as i64));

    if let Ok(track_id) = TrackId::try_from(format!("/io/solforged/clio/track/{}", track.track_id))
    {
        builder = builder.trackid(track_id);
    }
    if let Some(n) = track.track_number {
        builder = builder.track_number(n as i32);
    }
    if let Some(d) = track.disc_number {
        builder = builder.disc_number(d as i32);
    }
    if let Some(art_rel) = &track.art_path {
        let abs = library_root.join(art_rel);
        if abs.is_file() {
            builder = builder.art_url(format!("file://{}", abs.display()));
        }
    }
    builder.build()
}
