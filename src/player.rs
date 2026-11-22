//! The audio engine: one file at a time, decoded and played by rodio on the
//! default output device. In a file's place it plays a [`Stream`]: audio
//! that arrives while it plays, as a Sendspin server sends it.

use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Take},
    num::NonZero,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result};
use rodio::{
    ChannelCount, Decoder, DeviceSinkBuilder, MixerDeviceSink, Sample, SampleRate, Source,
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

/// How much of a stream waits in its feed before it plays, and again after
/// the feed ran dry: what rides out a chunk that comes late.
const AHEAD: Duration = Duration::from_millis(100);

/// How long a stream's audio takes from its feed to the ear: [`AHEAD`] in the
/// feed, and about [`BUFFER_FRAMES`] in the output device.
pub const LATENCY: Duration = Duration::from_millis(150);

/// Plays one file at a time.
pub struct Engine {
    /// The output device, opened by the first [`Engine::load`] and kept.
    device: Option<MixerDeviceSink>,
    /// The loaded file's player; a new one per file, so replacing a file
    /// never waits for the audio thread.
    player: Option<rodio::Player>,
    /// 0–1.
    volume: f32,
    /// Whether the server of the stream that plays muted it.
    muted: bool,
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
            muted: false,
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

    /// A player on the output device, which the first one opens.
    fn player(&mut self) -> Result<rodio::Player> {
        let device = match &self.device {
            Some(device) => device,
            None => self
                .device
                .insert(open_output().context("cannot open the audio output")?),
        };
        let player = rodio::Player::connect_new(device.mixer());
        player.set_volume(self.gain());
        Ok(player)
    }

    fn play_source(&mut self, source: impl Source + Send + 'static) -> Result<()> {
        // Only a stream is ever muted: its server did that.
        self.muted = false;
        let player = self.player()?;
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

    /// Plays `stream` as its audio arrives, in place of what is loaded;
    /// `muted` when its server says so.
    pub fn stream(&mut self, stream: Stream, muted: bool) -> Result<()> {
        self.muted = muted;
        let player = self.player()?;
        player.append(stream);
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
        self.set_muted(self.muted);
    }

    /// Mutes the stream that plays, or lets it be heard again.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(player) = &self.player {
            player.set_volume(self.gain());
        }
    }

    /// What the output is multiplied by.
    fn gain(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }
}

/// What a [`Feed`] and its [`Stream`] share.
#[derive(Default)]
struct Queue {
    /// The samples fed and not yet played.
    samples: VecDeque<Sample>,
    /// Whether the feed is gone: what waits is the last of the stream.
    fed: bool,
    /// Whether the stream is gone: nobody plays what is fed.
    unheard: bool,
}

/// The queue, also after a thread died holding it.
fn queue(shared: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where the audio of a [`Stream`] goes in. Dropping it ends the stream once
/// what waits has played.
pub struct Feed(Arc<Mutex<Queue>>);

impl Feed {
    /// Queues `pcm`: signed 16-bit samples, the low byte first, the channels
    /// in turn.
    pub fn write(&self, pcm: &[u8]) {
        let mut queue = queue(&self.0);
        if !queue.unheard {
            // Half a sample at the end would be no sample.
            let (samples, _) = pcm.as_chunks::<2>();
            let samples = samples.iter().map(|&bytes| i16::from_le_bytes(bytes));
            let samples = samples.map(|sample| Sample::from(sample) / 32768.0);
            queue.samples.extend(samples);
        }
    }

    /// Drops what is queued and not yet played.
    pub fn clear(&self) {
        queue(&self.0).samples.clear();
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        queue(&self.0).fed = true;
    }
}

/// Audio that arrives while it plays: silent until [`AHEAD`] of it waits,
/// and again whenever its feed runs dry, so that a late chunk is a pause
/// and not a crackle.
pub struct Stream {
    queue: Arc<Mutex<Queue>>,
    sample_rate: SampleRate,
    channels: ChannelCount,
    /// The samples taken from the queue, a hundredth of a second at a time,
    /// so that the queue is not locked for every sample.
    block: Vec<Sample>,
    /// How many samples of the block have played.
    played: usize,
    /// Whether the stream is silent until enough of it waits.
    filling: bool,
}

/// A feed for audio of `sample_rate` Hz in `channels` channels, and the
/// stream that plays what it is fed.
pub fn feed(sample_rate: u32, channels: u8) -> Result<(Feed, Stream)> {
    let shared = Arc::new(Mutex::new(Queue::default()));
    let stream = Stream {
        queue: Arc::clone(&shared),
        sample_rate: NonZero::new(sample_rate).context("a stream at 0 Hz")?,
        channels: NonZero::new(u16::from(channels)).context("a stream without channels")?,
        block: Vec::new(),
        played: 0,
        filling: true,
    };
    Ok((Feed(shared), stream))
}

impl Stream {
    /// How many samples play in `time`, over all channels.
    fn samples_in(&self, time: Duration) -> usize {
        let frames = u64::from(self.sample_rate.get()) * time.as_millis() as u64 / 1000;
        frames as usize * usize::from(self.channels.get())
    }

    /// Takes the next block from the queue, or silence while too little
    /// waits there. `false` once the stream is over.
    fn refill(&mut self) -> bool {
        let enough = self.samples_in(AHEAD);
        let block = self.samples_in(Duration::from_millis(10));
        let mut queue = queue(&self.queue);
        if queue.samples.is_empty() {
            if queue.fed {
                return false;
            }
            self.filling = true;
        } else if queue.fed || queue.samples.len() >= enough {
            self.filling = false;
        }
        self.block.clear();
        self.played = 0;
        if self.filling {
            self.block.resize(block, 0.0);
        } else {
            let taken = block.min(queue.samples.len());
            self.block.extend(queue.samples.drain(..taken));
        }
        true
    }
}

impl Iterator for Stream {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if self.played == self.block.len() && !self.refill() {
            return None;
        }
        let sample = self.block[self.played];
        self.played += 1;
        Some(sample)
    }
}

impl Source for Stream {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let mut queue = queue(&self.queue);
        queue.unheard = true;
        queue.samples.clear();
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream is silent until enough of it waits, plays what it was fed
    /// in order, plays what is left when its feed is gone, and then ends.
    #[test]
    fn a_stream_waits_plays_and_ends() -> Result<()> {
        // At 1,000 Hz in one channel, 100 samples are what must wait.
        let (feed, mut stream) = feed(1000, 1)?;
        let half: Vec<u8> = [0x00, 0x40].repeat(60);
        feed.write(&half);
        let silent: Vec<Sample> = stream.by_ref().take(20).collect();
        assert_eq!(silent, [0.0; 20]);

        // 0x4000 is half of full scale, 0xC000 as far below zero.
        feed.write(&half);
        feed.write(&[0x00, 0xC0]);
        drop(feed);
        let played: Vec<Sample> = stream.collect();
        let mut expected = vec![0.5; 120];
        expected.push(-0.5);
        assert_eq!(played, expected);
        Ok(())
    }
}
