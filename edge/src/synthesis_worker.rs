use std::env;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use ct_music_core::lan::{CAST_BITRATE, CAST_SAMPLE_RATE};
use fdk_aac_rs::encoder::{Aot, Bitrate, ChannelMode, Encoder, Transport};
use songwalker_core::dsp::engine::AudioEngine;
use songwalker_core::package::SongPackage;

const BLOCK: usize = 1024;
const MAX_INPUT_BYTES: u64 = 5_000_000;

pub(crate) const NSF_UNRESOLVED_STOP_MS: i64 = 600_000;

pub(crate) fn is_nintendo_source(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("nsf") || ext.eq_ignore_ascii_case("nsfe")
    })
}

pub fn is_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("spc" | "nsf" | "nsfe" | "sw" | "swa")
    )
}

pub fn run() -> Result<(), String> {
    let mut args = env::args_os().skip(2);
    let path = args.next().ok_or("missing source path")?;
    let number = |arg: Option<std::ffi::OsString>| -> Result<u64, String> {
        arg.and_then(|v| v.to_str()?.parse().ok())
            .ok_or_else(|| "invalid worker arguments".into())
    };
    let subsong = i32::try_from(number(args.next())?).map_err(|e| e.to_string())?;
    let position = number(args.next())?;
    let duration = number(args.next())?;
    let chip_fade_ms = args.next().map(|arg| number(Some(arg))).transpose()?;
    if args.next().is_some() || position >= duration || duration > 86_400_000 {
        return Err("invalid track bounds".into());
    }
    let path = Path::new(&path);
    let nintendo = is_nintendo_source(path);
    if chip_fade_ms.is_some_and(|fade| !nintendo || fade > duration) {
        return Err("invalid Nintendo fade bounds".into());
    }
    if nintendo && duration >= NSF_UNRESOLVED_STOP_MS as u64 {
        return Err("Nintendo source needs a verified playback duration".into());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_INPUT_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_INPUT_BYTES || !is_source(path) {
        return Err("unsupported or oversized source".into());
    }
    let rate = CAST_SAMPLE_RATE;
    let frames = (duration - position) * u64::from(rate) / 1000;
    let mut encoder = Encoder::builder()
        .aot(Aot::AacLc)
        .sample_rate(rate)
        .channel_mode(ChannelMode::Stereo)
        .bitrate(Bitrate::Cbr(CAST_BITRATE))
        .transport(Transport::Adts)
        .build()
        .map_err(|e| format!("AAC initialization: {e:?}"))?;
    let out = io::stdout().lock();
    let ext = path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "sw" | "swa") {
        if subsong != 0 {
            return Err("Songwalker source has no subsong selection".into());
        }
        let (source, archive) = if ext == "swa" {
            let archive = songwalker_core::archive::Archive::open(bytes)?;
            (archive.playback_source(None)?, Some(archive))
        } else {
            (String::from_utf8(bytes).map_err(|e| e.to_string())?, None)
        };
        let package = SongPackage::compile(&source)?;
        let mut engine = AudioEngine::new(f64::from(rate));
        super::song_assets::register(&mut engine, &package, path, archive.as_ref())?;
        engine.prepare_chips(package.score())?;
        let mut cursor = engine.render_cursor(package.score());
        let start = (position * u64::from(rate) / 1000) as usize;
        if start >= cursor.remaining() {
            return Err("Songwalker position exceeds its score duration".into());
        }
        cursor.seek(start);
        let (mut left, mut right) = ([0.0; BLOCK], [0.0; BLOCK]);
        encode(&mut encoder, out, frames, |pcm, size| {
            let count = cursor.render_stereo_into(&mut left[..size], &mut right[..size]);
            for (frame, pair) in pcm.chunks_exact_mut(2).take(count).enumerate() {
                pair[0] = quantize(left[frame]);
                pair[1] = quantize(right[frame]);
            }
            Ok(count)
        })
    } else {
        let mut source = super::chip::Chip::open(bytes, subsong, rate, position)?;
        let mut remaining = frames;
        let fade_frames = chip_fade_ms.unwrap_or_else(|| duration.min(5_000)) * u64::from(rate) / 1000;
        encode(&mut encoder, out, frames, |pcm, size| {
            source.fill(&mut pcm[..size * 2])?;
            if nintendo {
                for (index, pair) in pcm[..size * 2].chunks_exact_mut(2).enumerate() {
                    let left = remaining - index as u64 - 1;
                    if left < fade_frames {
                        for sample in pair {
                            *sample = (i64::from(*sample) * left as i64 / fade_frames as i64) as i16;
                        }
                    }
                }
            }
            remaining -= size as u64;
            Ok(size)
        })
    }
}

fn quantize(sample: f64) -> i16 {
    (sample.clamp(-1.0, 1.0) * f64::from(i16::MAX)).round() as i16
}

fn encode(
    encoder: &mut Encoder,
    mut out: impl Write,
    mut remaining: u64,
    mut render: impl FnMut(&mut [i16], usize) -> Result<usize, String>,
) -> Result<(), String> {
    let mut pcm = [0i16; BLOCK * 2];
    let mut adts = [0u8; 8192];
    while remaining != 0 {
        let frames = remaining.min(BLOCK as u64) as usize;
        pcm.fill(0);
        let count = render(&mut pcm, frames)?;
        if count == 0 {
            break;
        }
        let result = encoder
            .encode(&pcm, &mut adts)
            .map_err(|e| format!("AAC encode: {e:?}"))?;
        if result.in_samples() != pcm.len() {
            return Err("AAC did not accept a complete PCM block".into());
        }
        out.write_all(&adts[..result.out_bytes()])
            .map_err(|e| e.to_string())?;
        remaining -= count as u64;
    }
    // Flush the AAC delay with silent frames, without allocating a render of the song.
    pcm.fill(0);
    for _ in 0..2 {
        let result = encoder
            .encode(&pcm, &mut adts)
            .map_err(|e| format!("AAC flush: {e:?}"))?;
        out.write_all(&adts[..result.out_bytes()])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
