//! The audio engine: one file at a time, decoded and played by rodio on the
//! default output device.

use std::{fs::File, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use rodio::{
    Decoder, DeviceSinkBuilder, MixerDeviceSink,
    cpal::{
        self, BufferSize, SupportedBufferSize,
        traits::{DeviceTrait, HostTrait},
    },
    source::EmptyCallback,
};

/// How many frames to ask the output device to buffer: about 45 ms of music.
/// More rides out a slow decode; less makes pause and volume act sooner.
const BUFFER_FRAMES: u32 = 2048;

/// Plays one file at a time.
pub struct Engine {
    /// The output device, opened by the first [`Engine::load`] and kept.
    device: Option<MixerDeviceSink>,
    /// The loaded file's player; a new one per file, so replacing a file
    /// never waits for the audio thread.
    player: Option<rodio::Player>,
    /// 0–1.
    volume: f32,
    /// Counts loads: names the file an end-of-file report is about.
    generation: u64,
    /// Called on the audio thread when a file played to its end, with its
    /// generation.
    ended: Arc<dyn Fn(u64) + Send + Sync>,
}

impl Engine {
    /// An engine at `volume` (0–1) with nothing loaded.
    pub fn new(volume: f32, ended: impl Fn(u64) + Send + Sync + 'static) -> Self {
        Self {
            device: None,
            player: None,
            volume,
            generation: 0,
            ended: Arc::new(ended),
        }
    }

    /// Plays the file at `path` from its start, in place of the loaded one.
    pub fn load(&mut self, path: &Path) -> Result<()> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let source =
            Decoder::try_from(file).with_context(|| format!("cannot decode {}", path.display()))?;
        let device = match &self.device {
            Some(device) => device,
            None => self
                .device
                .insert(open_output().context("cannot open the audio output")?),
        };
        let player = rodio::Player::connect_new(device.mixer());
        player.set_volume(self.volume);
        self.generation += 1;
        let (ended, generation) = (Arc::clone(&self.ended), self.generation);
        player.append(source);
        // Runs once the decoder ahead of it is drained; a replaced player is
        // stopped instead and never reaches it.
        player.append(EmptyCallback::new(Box::new(move || ended(generation))));
        // Dropping the previous player stops its file.
        self.player = Some(player);
        Ok(())
    }

    /// Unloads the file.
    pub fn stop(&mut self) {
        self.player = None;
    }

    /// The generation of the last load.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether the loaded file is paused.
    pub fn paused(&self) -> bool {
        self.player.as_ref().is_some_and(rodio::Player::is_paused)
    }

    /// Pauses the loaded file, or resumes it.
    pub fn toggle(&self) {
        if let Some(player) = &self.player {
            if player.is_paused() {
                player.play();
            } else {
                player.pause();
            }
        }
    }

    /// How far into the loaded file playback is.
    pub fn position(&self) -> Duration {
        self.player
            .as_ref()
            .map_or(Duration::ZERO, rodio::Player::get_pos)
    }

    /// Moves playback of the loaded file to `position`.
    pub fn seek(&self, position: Duration) -> Result<()> {
        if let Some(player) = &self.player {
            player.try_seek(position).context("cannot seek")?;
        }
        Ok(())
    }

    /// The volume, 0–1.
    pub const fn volume(&self) -> f32 {
        self.volume
    }

    /// Sets the volume, 0–1.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        if let Some(player) = &self.player {
            player.set_volume(self.volume);
        }
    }
}

/// Opens the default output device.
fn open_output() -> Result<MixerDeviceSink> {
    let device = cpal::default_host()
        .default_output_device()
        .context("there is no output device")?;
    // A device refuses a buffer outside its own range, and Bluetooth
    // headphones take far less than built-in speakers do.
    let frames = match device.default_output_config()?.buffer_size() {
        SupportedBufferSize::Range { min, max } => BUFFER_FRAMES.clamp(*min, *max),
        SupportedBufferSize::Unknown => BUFFER_FRAMES,
    };
    let mut output = DeviceSinkBuilder::from_device(device)?
        .with_buffer_size(BufferSize::Fixed(frames))
        .open_stream()?;
    // Its drop message would end every log.
    output.log_on_drop(false);
    Ok(output)
}
