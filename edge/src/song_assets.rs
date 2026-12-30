use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use serde_json::Value;
use songwalker_core::archive::Archive;
use songwalker_core::compiler::InstrumentConfig;
use songwalker_core::dsp::composite::{CompositeChild, CompositeInstrument};
use songwalker_core::dsp::engine::AudioEngine;
use songwalker_core::dsp::sampler::{LoadedZone, SampleBuffer, Sampler};
use songwalker_core::package::SongPackage;
use songwalker_core::preset::{OscillatorConfig, SampleZone};

const ASSET_LIMIT: usize = 8 * 1024 * 1024;
const SAMPLE_BUDGET: usize = 2_000_000;

struct Assets<'a> {
    root: PathBuf,
    archive: Option<&'a Archive>,
    samples: usize,
}

pub fn register(
    engine: &mut AudioEngine,
    package: &SongPackage,
    source: &Path,
    archive: Option<&Archive>,
) -> Result<(), String> {
    let root = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut assets = Assets {
        root: root.canonicalize().map_err(|e| e.to_string())?,
        archive,
        samples: 0,
    };
    for preset in package.required_presets() {
        let (alias, name) = preset
            .split_once('/')
            .ok_or("preset must name a local library alias")?;
        let library = package
            .libraries()
            .iter()
            .find(|library| library.alias == alias)
            .ok_or("preset refers to an undeclared local library")?;
        let index = relative(Path::new(""), &library.index)?;
        let bytes = assets.read(&index)?;
        verify(&bytes, &library.sha256)?;
        let index_json: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let entry = index_json["entries"]
            .as_array()
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| entry["type"] == "preset" && entry["name"] == name)
            })
            .ok_or("preset is missing from the local library index")?;
        let file = entry["path"].as_str().ok_or("preset has no path")?;
        let path = relative(parent(&index), file)?;
        let bytes = assets.read(&path)?;
        let digest = index_json["integrity"][file]
            .as_str()
            .or_else(|| entry["sha256"].as_str())
            .ok_or("preset has no pinned checksum")?;
        verify(&bytes, digest)?;
        let descriptor: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let node = descriptor
            .get("graph")
            .or_else(|| descriptor.get("node"))
            .ok_or("preset has no graph")?;
        match assets.node(node, parent(&path), 0)? {
            CompositeChild::Sampler(sampler) => engine.register_preset(preset.clone(), sampler),
            CompositeChild::Composite(composite) => {
                engine.register_composite(preset.clone(), *composite)
            }
            child @ CompositeChild::Oscillator(_) => engine.register_composite(
                preset.clone(),
                CompositeInstrument::new_layer(vec![child], None),
            ),
        }
    }
    Ok(())
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or_else(|| Path::new(""))
}

fn relative(base: &Path, value: &str) -> Result<PathBuf, String> {
    if value.contains([':', '\\', '?', '#']) {
        return Err("only local preset assets can play on this station".into());
    }
    let mut path = base.to_path_buf();
    for part in Path::new(value).components() {
        match part {
            Component::Normal(name) => path.push(name),
            Component::CurDir => (),
            Component::ParentDir if path.pop() => (),
            _ => return Err("asset path escapes the local library".into()),
        }
    }
    if path.as_os_str().is_empty() {
        return Err("asset has an empty path".into());
    }
    Ok(path)
}

fn verify(bytes: &[u8], digest: &str) -> Result<(), String> {
    if !ct_music_core::blob::sha256_hex(bytes).eq_ignore_ascii_case(digest) {
        return Err("preset asset checksum mismatch".into());
    }
    Ok(())
}

impl Assets<'_> {
    fn read(&self, path: &Path) -> Result<Vec<u8>, String> {
        if let Some(archive) = self.archive {
            let path = path.to_str().ok_or("non-UTF-8 asset path")?;
            let reference = format!("./{path}");
            let entry = archive
                .manifest()
                .files
                .iter()
                .find(|entry| entry.reference.as_deref() == Some(&reference) || entry.path == path)
                .ok_or("asset missing from Songwalker Archive")?;
            if entry.size > ASSET_LIMIT {
                return Err("archive asset exceeds the station limit".into());
            }
            return archive.file(&entry.path);
        }
        let file = self
            .root
            .join(path)
            .canonicalize()
            .map_err(|e| e.to_string())?;
        if !file.starts_with(&self.root) || !fs::metadata(&file).is_ok_and(|m| m.is_file()) {
            return Err("asset is outside the local library".into());
        }
        let mut bytes = Vec::new();
        File::open(file)
            .and_then(|file| file.take(ASSET_LIMIT as u64 + 1).read_to_end(&mut bytes))
            .map_err(|e| e.to_string())?;
        if bytes.len() > ASSET_LIMIT {
            return Err("preset asset exceeds the station limit".into());
        }
        Ok(bytes)
    }

    fn node(&mut self, node: &Value, base: &Path, depth: usize) -> Result<CompositeChild, String> {
        if depth >= 8 {
            return Err("preset graph exceeds the nesting limit".into());
        }
        match node["type"].as_str() {
            Some("sampler") => {
                let config = &node["config"];
                let zones = config["zones"]
                    .as_array()
                    .filter(|zones| zones.len() <= 64)
                    .ok_or("invalid sampler zone count")?;
                let mut loaded = Vec::new();
                for zone in zones {
                    loaded.push(self.zone(zone.clone(), base)?);
                }
                let drums = config["isDrumKit"]
                    .as_bool()
                    .or_else(|| config["oneShot"].as_bool())
                    .unwrap_or(false);
                let mut sampler = Sampler::new(loaded, drums);
                if let Some(envelope) = config
                    .get("envelope")
                    .or_else(|| config.get("defaultEnvelope"))
                {
                    sampler.envelope =
                        Some(serde_json::from_value(envelope.clone()).map_err(|e| e.to_string())?);
                }
                Ok(CompositeChild::Sampler(sampler))
            }
            Some("composite") => {
                let children = node["children"]
                    .as_array()
                    .filter(|children| children.len() <= 16)
                    .ok_or("invalid composite child count")?
                    .iter()
                    .map(|child| self.node(child, base, depth + 1))
                    .collect::<Result<Vec<_>, _>>()?;
                let config = &node["config"];
                let composite = if node["mode"] == "split" {
                    let points = config
                        .get("splitPoints")
                        .or_else(|| node.get("splitPoints"));
                    CompositeInstrument::new_split(
                        children,
                        points
                            .map(|v| serde_json::from_value(v.clone()))
                            .transpose()
                            .map_err(|e| e.to_string())?,
                    )
                } else {
                    let levels = config.get("mixLevels").or_else(|| node.get("mixLevels"));
                    CompositeInstrument::new_layer(
                        children,
                        levels
                            .map(|v| serde_json::from_value(v.clone()))
                            .transpose()
                            .map_err(|e| e.to_string())?,
                    )
                };
                Ok(CompositeChild::Composite(Box::new(composite)))
            }
            Some("oscillator") => {
                let config = node.get("config").unwrap_or(node);
                let osc: OscillatorConfig =
                    serde_json::from_value(config.clone()).map_err(|e| e.to_string())?;
                let waveform = serde_json::to_value(osc.waveform).map_err(|e| e.to_string())?;
                let env = osc.envelope;
                Ok(CompositeChild::Oscillator(InstrumentConfig {
                    waveform: waveform.as_str().unwrap_or("sine").into(),
                    partials: osc.partials,
                    brightness: osc.brightness,
                    lowpass: osc.lowpass,
                    highpass: osc.highpass,
                    tremolo_rate: osc.tremolo_rate,
                    tremolo_depth: osc.tremolo_depth,
                    vibrato_depth: osc.vibrato_depth,
                    filter_motion: osc.filter_motion,
                    mixer: osc.mixer,
                    detune: osc.detune,
                    attack: env.as_ref().map(|v| v.attack),
                    decay: env.as_ref().map(|v| v.decay),
                    sustain: env.as_ref().map(|v| v.sustain),
                    release: env.as_ref().map(|v| v.release),
                    ..Default::default()
                }))
            }
            _ => Err("unsupported Songwalker preset node".into()),
        }
    }

    fn zone(&mut self, mut value: Value, base: &Path) -> Result<LoadedZone, String> {
        if value.get("keyRange").is_none() {
            value["keyRange"] = serde_json::json!({"low": 0, "high": 127});
        }
        if let Some(path) = value["audio"]
            .as_object_mut()
            .and_then(|audio| audio.remove("path"))
        {
            value["audio"]["url"] = path;
        }
        let zone: SampleZone = serde_json::from_value(value).map_err(|e| e.to_string())?;
        use songwalker_core::preset::{AudioCodec, AudioReference};
        let decode = |data: &str| {
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|e| e.to_string())
        };
        let (bytes, codec) = match &zone.audio {
            AudioReference::External { url, codec, sha256 } => {
                let bytes = self.read(&relative(base, url)?)?;
                verify(
                    &bytes,
                    sha256.as_deref().ok_or("sample has no pinned checksum")?,
                )?;
                (bytes, codec.clone())
            }
            AudioReference::InlineFile { data, codec } => (decode(data)?, codec.clone()),
            AudioReference::InlinePcm {
                data,
                bits_per_sample: 16,
            } => (decode(data)?, AudioCodec::Raw),
            _ => return Err("linked sample needs a verified local file".into()),
        };
        if !(8_000..=96_000).contains(&zone.sample_rate) {
            return Err("invalid sample rate".into());
        }
        let budget = SAMPLE_BUDGET - self.samples;
        let samples = match codec {
            AudioCodec::Wav => wav(&bytes, zone.sample_rate, budget)?,
            AudioCodec::Raw if bytes.len() % 2 == 0 && bytes.len() / 2 <= budget => bytes
                .chunks_exact(2)
                .map(|v| f64::from(i16::from_le_bytes([v[0], v[1]])) / 32768.0)
                .collect(),
            _ => return Err("unsupported sample encoding or sample budget exceeded".into()),
        };
        self.samples += samples.len();
        Ok(LoadedZone::from_zone(
            &zone,
            SampleBuffer::new(samples, zone.sample_rate),
        ))
    }
}

fn wav(bytes: &[u8], rate: u32, budget: usize) -> Result<Vec<f64>, String> {
    let mut reader = hound::WavReader::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let spec = reader.spec();
    if spec.sample_rate != rate
        || !(1..=2).contains(&spec.channels)
        || reader.duration() as usize > budget
        || !(1..=32).contains(&spec.bits_per_sample)
    {
        return Err("sample WAV exceeds its declared format or playback budget".into());
    }
    let mut frames = Vec::with_capacity(reader.duration() as usize);
    let channels = usize::from(spec.channels);
    let scale = (1u64 << (spec.bits_per_sample - 1)) as f64;
    let mut sample = 0.0;
    let mut samples = match spec.sample_format {
        hound::SampleFormat::Int => Box::new(
            reader
                .samples::<i32>()
                .map(|v| v.map(|v| f64::from(v) / scale)),
        ) as Box<dyn Iterator<Item = _>>,
        hound::SampleFormat::Float => Box::new(reader.samples::<f32>().map(|v| v.map(f64::from))),
    };
    for (index, value) in samples.by_ref().enumerate() {
        sample += value.map_err(|e| e.to_string())?;
        if (index + 1) % channels == 0 {
            frames.push(sample / channels as f64);
            sample = 0.0;
        }
    }
    Ok(frames)
}
