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

fn decode(bytes: Vec<u8>) -> Option<Stereo> {
    let stream = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let mut format = symphonia::default::get_probe()
        .format(
            &Hint::new(),
            stream,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .ok()?
        .format;
    let track = format.tracks().iter().find(|track| {
        track.codec_params.codec != CODEC_TYPE_NULL
            && symphonia::default::get_codecs()
                .get_codec(track.codec_params.codec)
                .is_some()
    })?;
    let id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .ok()?;
    let mut stereo = Stereo {
        channels: [Vec::new(), Vec::new()],
        rate: 0,
    };
    let mut buffer: Option<SampleBuffer<f32>> = None;
    while let Ok(packet) = format.next_packet() {
        if packet.track_id() != id {
            continue;
        }
        let Ok(decoded) = decoder.decode(&packet) else {
            break;
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count();
        // Bound decoded memory even if a container claims an unreasonable sample rate.
        if !(1..=384_000).contains(&spec.rate) || channels == 0 {
            break;
        }
        let rate = spec.rate as i32;
        if stereo.rate != 0 && stereo.rate != rate {
            break;
        }
        stereo.rate = rate;
        let remaining = rate as usize * MAX_SECONDS - stereo.channels[0].len();
        let samples =
            buffer.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if samples.capacity() < decoded.capacity() * channels {
            *samples = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        samples.copy_interleaved_ref(decoded);
        for frame in samples.samples().chunks_exact(channels).take(remaining) {
            let (left, right) = match frame {
                [mono] => (*mono, *mono),
                [left, right] => (*left, *right),
                _ => {
                    let mono = frame.iter().sum::<f32>() / channels as f32;
                    (mono, mono)
                }
            };
            stereo.channels[0].push(left);
            stereo.channels[1].push(right);
        }
        if stereo.channels[0].len() == rate as usize * MAX_SECONDS {
            break;
        }
    }
    (!stereo.channels[0].is_empty()).then_some(stereo)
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
