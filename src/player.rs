//! The audio engine: one file at a time, decoded and played by rodio on the
//! default output device.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Take},
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use rodio::{
    Decoder, DeviceSinkBuilder, MixerDeviceSink, Source,
    cpal::{
        self, BufferSize, SupportedBufferSize,
        traits::{DeviceTrait, HostTrait},
    },
    decoder::DecoderError,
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
        let error = match Decoder::try_from(file) {
            Ok(source) => return self.play_source(source),
            Err(error) => error,
        };
        let context = || format!("cannot decode {}", path.display());
        if matches!(error, DecoderError::IoError(_) | DecoderError::DecodeError(_))
            && let Some(source) = recover_mp4(path).with_context(context)?
        {
            return self.play_source(source);
        }
        Err(error).with_context(context)
    }

    fn play_source(&mut self, source: impl Source + Send + 'static) -> Result<()> {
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

/// Symphonia scans top-level MP4 boxes before playing. If a file has junk
/// after its complete media, retry with a seekable view that ends before it.
fn recover_mp4(path: &Path) -> Result<Option<Decoder<FilePrefix>>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let Some(end) = mp4_prefix(&mut file, len)? else {
        return Ok(None);
    };
    file.rewind()?;
    let source = Decoder::builder()
        .with_data(FilePrefix {
            data: file.take(end),
            end,
        })
        .with_byte_len(end)
        .build()?;
    Ok(Some(source))
}

/// Finds an invalid suffix after a complete, unfragmented MP4 box layout.
/// Keep original offsets and leave files with truncated media unrepaired.
fn mp4_prefix(file: &mut File, len: u64) -> io::Result<Option<u64>> {
    let mut offset = 0;
    let (mut movie, mut media) = (false, false);
    while len - offset >= 8 {
        file.seek(SeekFrom::Start(offset))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let [a, b, c, d, kind @ ..] = header;
        if (offset == 0 && &kind != b"ftyp") || matches!(&kind, b"moof" | b"sidx") {
            return Ok(None);
        }
        let remaining = len - offset;
        let (size, header_len) = match u32::from_be_bytes([a, b, c, d]) {
            0 => (remaining, 8), // Extends to EOF.
            1 if remaining >= 16 => {
                let mut extended = [0; 8];
                file.read_exact(&mut extended)?;
                (u64::from_be_bytes(extended), 16)
            }
            1 => (1, 16), // Incomplete extended header.
            size => (u64::from(size), 8),
        };
        let header_len = header_len + if &kind == b"uuid" { 16 } else { 0 };
        if !(header_len..=remaining).contains(&size) {
            if matches!(&kind, b"moov" | b"mdat") {
                return Ok(None);
            }
            break;
        }
        movie |= &kind == b"moov";
        media |= &kind == b"mdat";
        offset += size;
    }
    Ok((movie && media && offset < len).then_some(offset))
}

struct FilePrefix {
    data: Take<File>,
    end: u64,
}

impl Read for FilePrefix {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.data.read(buf)
    }
}

impl Seek for FilePrefix {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let from = match from {
            SeekFrom::End(delta) => SeekFrom::Start(
                self.end
                    .checked_add_signed(delta)
                    .ok_or(io::ErrorKind::InvalidInput)?,
            ),
            from => from,
        };
        let pos = self.data.get_mut().seek(from)?;
        self.data.set_limit(self.end.saturating_sub(pos));
        Ok(pos)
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
