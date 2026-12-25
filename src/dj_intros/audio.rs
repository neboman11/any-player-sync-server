use std::{
    ffi::{CString, c_char},
    io::Cursor,
    path::Path,
    ptr::{self, NonNull},
    slice,
};

use anyhow::{Context, ensure};
use sherpa_onnx::LinearResampler;
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, DecoderOptions},
    errors::Error as DecodeError,
    formats::FormatOptions,
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
};

const MODEL_RATE: i32 = 44_100;
const MAX_SECONDS: usize = 90;

struct Stereo {
    channels: [Vec<f32>; 2],
    rate: i32,
}

/// Calls `frame(rate, left, right)` for each decoded frame, as stereo, until it returns false.
/// Returns true only when the whole stream decoded cleanly to its end at one sample rate.
fn decode_frames(bytes: Vec<u8>, mut frame: impl FnMut(i32, f32, f32) -> bool) -> bool {
    let stream = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let Ok(probed) = symphonia::default::get_probe().format(
        &Hint::new(),
        stream,
        &FormatOptions {
            enable_gapless: true,
            ..Default::default()
        },
        &MetadataOptions::default(),
    ) else {
        return false;
    };
    let mut format = probed.format;
    let Some(track) = format.tracks().iter().find(|track| {
        track.codec_params.codec != CODEC_TYPE_NULL
            && symphonia::default::get_codecs()
                .get_codec(track.codec_params.codec)
                .is_some()
    }) else {
        return false;
    };
    let id = track.id;
    let Ok(mut decoder) =
        symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())
    else {
        return false;
    };
    let mut stream_rate = 0;
    let mut buffer: Option<SampleBuffer<f32>> = None;
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(DecodeError::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                return stream_rate != 0;
            }
            Err(_) => return false,
        };
        if packet.track_id() != id {
            continue;
        }
        let Ok(decoded) = decoder.decode(&packet) else {
            return false;
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count();
        // Bound decoded memory even if a container claims an unreasonable sample rate.
        if !(1..=384_000).contains(&spec.rate) || channels == 0 {
            return false;
        }
        let rate = spec.rate as i32;
        if stream_rate != 0 && stream_rate != rate {
            return false;
        }
        stream_rate = rate;
        let samples =
            buffer.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if samples.capacity() < decoded.capacity() * channels {
            *samples = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        samples.copy_interleaved_ref(decoded);
        for samples in samples.samples().chunks_exact(channels) {
            let (left, right) = match samples {
                [mono] => (*mono, *mono),
                [left, right] => (*left, *right),
                _ => {
                    let mono = samples.iter().sum::<f32>() / channels as f32;
                    (mono, mono)
                }
            };
            if !frame(rate, left, right) {
                return false;
            }
        }
    }
}

fn decode(bytes: Vec<u8>) -> Option<Stereo> {
    let mut stereo = Stereo {
        channels: [Vec::new(), Vec::new()],
        rate: 0,
    };
    decode_frames(bytes, |rate, left, right| {
        stereo.rate = rate;
        stereo.channels[0].push(left);
        stereo.channels[1].push(right);
        stereo.channels[0].len() < rate as usize * MAX_SECONDS
    });
    (!stereo.channels[0].is_empty()).then_some(stereo)
}

/// Loudness envelope resolution for fade-out detection.
pub(super) const BLOCK_MS: usize = 250;

/// How a complete track ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ending {
    /// How long before the end its fade-out is half done; None when it does not fade out.
    pub(super) outro_ms: Option<i32>,
    /// What follows its music: the inaudible tail of a fade or ring-out, and silence.
    pub(super) silence_ms: i32,
}

/// How a complete track ends. Decodes the whole track, keeping only a [BLOCK_MS] power envelope.
pub(super) fn ending(bytes: Vec<u8>) -> Option<Ending> {
    let mut blocks = Vec::new();
    let (mut sum, mut count, mut width, mut frames) = (0_f64, 0, 0, 0_u64);
    let mut stream_rate = 0;
    let complete = decode_frames(bytes, |rate, left, right| {
        if width == 0 {
            stream_rate = rate;
            width = rate as usize * BLOCK_MS / 1000;
        }
        sum += f64::from(left * left + right * right) / 2.0;
        count += 1;
        frames += 1;
        if count == width {
            blocks.push((sum / count as f64) as f32);
            (sum, count) = (0.0, 0);
        }
        true
    });
    if !complete || width == 0 {
        return None;
    }
    if count > 0 {
        blocks.push((sum / count as f64) as f32);
    }
    let total_ms = (frames * 1000 / stream_rate as u64) as i64;
    Some(Ending {
        outro_ms: outro_from_blocks(&blocks, total_ms),
        silence_ms: trailing_silence_ms(&blocks, total_ms),
    })
}

/// The time after the music's end, on the same envelope as [outro_from_blocks]; 0 for a track
/// that is silent throughout.
pub(super) fn trailing_silence_ms(blocks: &[f32], total_ms: i64) -> i32 {
    let Some(end) = music_end(blocks, find_fade(blocks)) else {
        return 0;
    };
    let audible_ms = (end as i64 + 1) * BLOCK_MS as i64;
    i32::try_from((total_ms - audible_ms).max(0)).unwrap_or(0)
}

/// Below this level a block is silent however quiet the track is.
const SILENCE_DB: f32 = -60.0;
/// An ending this far below the level it falls from is no longer heard as music.
const INAUDIBLE_DROP_DB: f32 = 25.0;

fn db(power: f32) -> f32 {
    10.0 * (power.max(1e-12)).log10()
}

/// The last block still heard as music: within [INAUDIBLE_DROP_DB] of the level `fade` started from,
/// or of the track's level 5–15 s before its last sound, so a quiet closing section is kept.
fn music_end(blocks: &[f32], fade: Option<Fade>) -> Option<usize> {
    let end = blocks.iter().rposition(|&power| db(power) > SILENCE_DB)?;
    let level = match fade {
        Some(fade) => fade.body_db,
        None if end >= 60 => {
            let mut section: Vec<f32> = blocks[end - 60..end - 20].iter().map(|&p| db(p)).collect();
            section.sort_by(f32::total_cmp);
            section[section.len() / 2]
        }
        None => return Some(end),
    };
    let floor = (level - INAUDIBLE_DROP_DB).max(SILENCE_DB);
    blocks.iter().rposition(|&power| db(power) > floor)
}

/// Where a fade-out starts and the level it starts from.
#[derive(Clone, Copy)]
struct Fade {
    start: usize,
    body_db: f32,
}

/// Fade-out detection on mean-power blocks of [BLOCK_MS].
///
/// Walking back from the last block above -60 dBFS, the fade starts at the last 1 s level within
/// 4 dB of the median level of the 10 s before it, so a fade from a quiet final section counts.
/// It lasts 2–25 s, never swells back by more than 4 dB, and ends at least 20 dB below where it
/// started. Abrupt endings, short ring-outs, long quiet codas and swells are not fades.
fn find_fade(blocks: &[f32]) -> Option<Fade> {
    let end = blocks.iter().rposition(|&power| db(power) > SILENCE_DB)?;
    // At least 10 s of audible track; shorter clips have no meaningful body level.
    if end < 40 {
        return None;
    }
    let smoothed: Vec<f32> = (0..=end)
        .map(|i| {
            let window = &blocks[i.saturating_sub(2)..=(i + 1).min(end)];
            db(window.iter().sum::<f32>() / window.len() as f32)
        })
        .collect();
    let before = |i: usize| {
        let mut window = smoothed[i.saturating_sub(40)..i].to_vec();
        window.sort_by(f32::total_cmp);
        window[window.len() / 2]
    };
    let start = (8..end).rev().find(|&i| smoothed[i] >= before(i) - 4.0)?;
    let body = before(start);
    let blocks_long = end - start;
    if !(8..=100).contains(&blocks_long) {
        return None;
    }
    let tail = &smoothed[end.saturating_sub(4)..end];
    if tail.iter().sum::<f32>() / tail.len() as f32 > body - 20.0 {
        return None;
    }
    let mut quietest = f32::INFINITY;
    for &level in &smoothed[start..=end] {
        if level > quietest + 4.0 {
            return None;
        }
        quietest = quietest.min(level);
    }
    Some(Fade {
        start,
        body_db: body,
    })
}

/// The time from the middle of the audible part of a fade-out to the end of a track of `total_ms`,
/// which includes the [trailing_silence_ms]; None when the track does not fade out.
pub(super) fn outro_from_blocks(blocks: &[f32], total_ms: i64) -> Option<i32> {
    let fade = find_fade(blocks)?;
    let end = music_end(blocks, Some(fade))?.max(fade.start);
    let block = BLOCK_MS as i64;
    let midpoint = ((fade.start as i64 + 1) * block + (end as i64 + 1) * block) / 2;
    i32::try_from(total_ms - midpoint).ok().filter(|ms| *ms > 0)
}

pub(super) fn onset_ms(vocals: [&[f32]; 2], mix: [&[f32]; 2], rate: usize) -> i32 {
    let frames = vocals
        .into_iter()
        .chain(mix)
        .map(<[f32]>::len)
        .min()
        .unwrap_or(0);
    let width = rate / 20;
    // Compare mean-square power: no square roots are needed for RMS thresholds.
    const FLOOR_SQUARED: f32 = 0.000_031_622_777; // 10^(-45/10)
    const RATIO_SQUARED: f32 = 0.125 * 0.125;
    let power = |channels: [&[f32]; 2], start: usize| {
        channels
            .into_iter()
            .flat_map(|channel| &channel[start..start + width])
            .map(|s| s * s)
            .sum::<f32>()
            / (2 * width) as f32
    };
    let mut vocal_mask = 0_u8;
    for index in 0..frames / width {
        let start = index * width;
        let vocal = power(vocals, start);
        vocal_mask = ((vocal_mask << 1) & 0x3f)
            | u8::from(vocal >= FLOOR_SQUARED && vocal >= RATIO_SQUARED * power(mix, start));
        if index >= 5 && vocal_mask.count_ones() >= 4 {
            return (index as i32 - 5) * 50;
        }
    }
    (frames * 1000 / rate) as i32
}

// The shared library is linked by sherpa-onnx-sys (also used by LinearResampler).
// These definitions match sherpa-onnx v1.13.8's c-api.h.
#[repr(C)]
struct SpleeterConfig {
    vocals: *const c_char,
    accompaniment: *const c_char,
}

#[repr(C)]
struct UvrConfig {
    model: *const c_char,
}

#[repr(C)]
struct ModelConfig {
    spleeter: SpleeterConfig,
    uvr: UvrConfig,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
}

#[repr(C)]
struct Config {
    model: ModelConfig,
}

#[repr(C)]
struct SeparatorHandle {
    _opaque: [u8; 0],
}

#[repr(C)]
struct Stem {
    samples: *mut *mut f32,
    num_channels: i32,
    n: i32,
}

#[repr(C)]
struct Output {
    stems: *const Stem,
    num_stems: i32,
    sample_rate: i32,
}

unsafe extern "C" {
    fn SherpaOnnxCreateOfflineSourceSeparation(config: *const Config) -> *mut SeparatorHandle;
    fn SherpaOnnxDestroyOfflineSourceSeparation(ss: *const SeparatorHandle);
    fn SherpaOnnxOfflineSourceSeparationGetOutputSampleRate(ss: *const SeparatorHandle) -> i32;
    fn SherpaOnnxOfflineSourceSeparationProcess(
        ss: *const SeparatorHandle,
        samples: *const *const f32,
        num_channels: i32,
        num_samples: i32,
        sample_rate: i32,
    ) -> *const Output;
    fn SherpaOnnxDestroySourceSeparationOutput(output: *const Output);
}

pub(super) struct Separator(NonNull<SeparatorHandle>);

impl Separator {
    pub(super) fn load(vocals: &Path, accompaniment: &Path) -> anyhow::Result<Self> {
        ensure!(
            vocals.is_file() && accompaniment.is_file(),
            "Spleeter model files are missing"
        );
        let vocals = CString::new(vocals.as_os_str().as_encoded_bytes())?;
        let accompaniment = CString::new(accompaniment.as_os_str().as_encoded_bytes())?;
        let config = Config {
            model: ModelConfig {
                spleeter: SpleeterConfig {
                    vocals: vocals.as_ptr(),
                    accompaniment: accompaniment.as_ptr(),
                },
                uvr: UvrConfig { model: ptr::null() },
                num_threads: 2,
                debug: 0,
                provider: c"cpu".as_ptr(),
            },
        };
        // SAFETY: config and its strings live for this call; C copies the configuration.
        let raw = unsafe { SherpaOnnxCreateOfflineSourceSeparation(&config) };
        let separator = Self(NonNull::new(raw).context("could not create Spleeter separator")?);
        // SAFETY: the live handle belongs to separator.
        let rate =
            unsafe { SherpaOnnxOfflineSourceSeparationGetOutputSampleRate(separator.0.as_ptr()) };
        ensure!(rate == MODEL_RATE, "unexpected Spleeter sample rate");
        Ok(separator)
    }

    pub(super) fn analyze(&self, bytes: Vec<u8>) -> anyhow::Result<super::Timing> {
        let Some(mut mix) = decode(bytes) else {
            return Ok(None);
        };
        if mix.rate != MODEL_RATE {
            let resampler = LinearResampler::create(mix.rate, MODEL_RATE)
                .context("could not resample audio")?;
            for channel in &mut mix.channels {
                *channel = resampler.resample(channel, true);
                resampler.reset();
            }
        }
        let [left, right] = mix.channels.each_ref().map(Vec::as_slice);
        if left.is_empty() {
            return Ok(None);
        }
        let pointers = [left.as_ptr(), right.as_ptr()];
        // SAFETY: both channels have the same bounded length and are live for the entire call.
        let out = unsafe {
            SherpaOnnxOfflineSourceSeparationProcess(
                self.0.as_ptr(),
                pointers.as_ptr(),
                2,
                left.len() as i32,
                MODEL_RATE,
            )
        };
        let output =
            SeparationOutput(NonNull::new(out.cast_mut()).context("Spleeter produced no output")?);
        let vocals = output.vocals().context("invalid Spleeter vocals stem")?;
        let rate = MODEL_RATE as usize;
        let analyzed = (left.len().min(vocals[0].len()) * 1000 / rate) as i32;
        Ok(Some((onset_ms(vocals, [left, right], rate), analyzed)))
    }
}

impl Drop for Separator {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the handle created by the C API.
        unsafe { SherpaOnnxDestroyOfflineSourceSeparation(self.0.as_ptr()) };
    }
}

struct SeparationOutput(NonNull<Output>);

impl SeparationOutput {
    fn vocals(&self) -> Option<[&[f32]; 2]> {
        // SAFETY: the C output owns the stem and its channel arrays until this wrapper drops.
        unsafe {
            let out = self.0.as_ref();
            if out.num_stems != 2 || out.sample_rate != MODEL_RATE {
                return None;
            }
            let stem = out.stems.as_ref()?; // Spleeter always returns vocals at index zero.
            if stem.num_channels != 2 || stem.n <= 0 || stem.samples.is_null() {
                return None;
            }
            let channels = slice::from_raw_parts(stem.samples, 2);
            if channels.iter().any(|channel| channel.is_null()) {
                return None;
            }
            Some([
                slice::from_raw_parts(channels[0], stem.n as usize),
                slice::from_raw_parts(channels[1], stem.n as usize),
            ])
        }
    }
}

impl Drop for SeparationOutput {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the output created by the C API.
        unsafe { SherpaOnnxDestroySourceSeparationOutput(self.0.as_ptr()) };
    }
}
