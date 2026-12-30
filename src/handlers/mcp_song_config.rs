//! Scoped edits to an existing Music catalog entry.

use anyhow::{bail, Context, Result};
use git2::FileMode;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{mcp_taste::McpCaller, write::{write_files_to_repo_at_tip, FileChange}};
use crate::{access::RepoRole, AppState};

pub const REPO: &str = "clevos-music";
pub const BRANCH: &str = "main";
pub const READ: &str = "music_song_config_get";
pub const UPDATE: &str = "music_song_config_update";
const TEXT_FIELDS: &[&str] = &["title", "artist", "album", "album_artist", "genres"];

pub fn schema(write: bool) -> Value {
    let mut schema = json!({
        "type": "object", "additionalProperties": false,
        "properties": {
            "key": {"type": "string", "pattern": "^[a-zA-Z0-9_-]{1,80}$"},
            "track_id": {"type": "integer", "minimum": 1}
        },
        "required": ["key", "track_id"]
    });
    if write {
        schema["required"] = json!(["key", "track_id", "expected_revision"]);
        schema["properties"]["expected_revision"] = json!({"type":"string","pattern":"^[a-f0-9]{64}$"});
        schema["properties"]["metadata"] = json!({"type":"object","additionalProperties":false,"properties":{
            "title":{"type":"string","maxLength":300},
            "artist":{"type":"string","maxLength":300},
            "album":{"type":"string","maxLength":300},
            "album_artist":{"type":"string","maxLength":300},
            "genres":{"type":"array","maxItems":20,"items":{"type":"string","maxLength":80}}
        }});
        schema["properties"]["chip_timing"] = json!({"type":["object","null"],
            "description":"Exact chip source, zero-based subsong, and stop or fade override in milliseconds.",
            "additionalProperties":false,"required":["source_sha256","subsong"],
            "properties":{
                "source_sha256":{"type":"string","pattern":"^[a-f0-9]{64}$"},
                "subsong":{"type":"integer","minimum":0,"maximum":255},
                "end_ms":{"type":"integer","minimum":1,"maximum":600000},
                "fade_ms":{"type":"integer","minimum":0,"maximum":600000}
            }});
        schema["properties"]["tuning"] = json!({"type":["object","null"],"description":"Validated SPC analyzer patch bundle, or null to remove it."});
    }
    schema
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    key: String,
    track_id: u64,
    #[serde(default)]
    expected_revision: Option<String>,
    #[serde(default)]
    metadata: serde_json::Map<String, Value>,
    #[serde(default)]
    tuning: Value,
    #[serde(default)]
    chip_timing: Value,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_text(text: &str, limit: usize) -> bool {
    text.len() <= limit * 4 && text.chars().count() <= limit && !text.chars().any(char::is_control)
}

fn validate_tags(values: &serde_json::Map<String, Value>) -> Result<()> {
    for (field, value) in values {
        if !TEXT_FIELDS.contains(&field.as_str()) {
            bail!("Unknown metadata field {field}");
        }
        let valid = if field == "genres" {
            value.as_array().is_some_and(|tags| tags.len() <= 20 && tags.iter().all(|tag| {
                tag.as_str().is_some_and(|text| valid_text(text, 80) && !text.trim().is_empty())
            }))
        } else {
            value.as_str().is_some_and(|text| valid_text(text, 300) && (field != "title" || !text.trim().is_empty()))
        };
        if !valid {
            bail!("Invalid value for {field}");
        }
    }
    Ok(())
}

fn a4_hz(value: &Value) -> Option<f64> {
    value.as_f64().filter(|hz| hz.is_finite() && *hz > 0.0)
}

fn validate_reference(reference: &Value, target: f64) -> Result<bool> {
    let fields = reference.as_object().context("Invalid SPC tuning reference metadata")?;
    let keys = ["source_a4_hz", "final_a4_hz", "reference_method",
        "reference_support_samples", "reference_total_samples"];
    if fields.keys().any(|key| !keys.contains(&key.as_str())) {
        bail!("Invalid SPC tuning reference metadata");
    }
    let frequency = |key| fields.get(key).map(|value| a4_hz(value).context("Invalid A4 reference")).transpose();
    let source = frequency("source_a4_hz")?;
    let final_a4 = frequency("final_a4_hz")?;
    let count = |key| fields.get(key).map(|value| {
        value.as_u64().filter(|n| (2..=256).contains(n)).context("Invalid tuning reference sample count")
    }).transpose();
    let support = count("reference_support_samples")?;
    let total = count("reference_total_samples")?;
    if (source.is_some() != support.is_some()) || support.is_some() != total.is_some()
        || support.zip(total).is_some_and(|(support, total)| support > total || support <= total / 2)
    {
        bail!("Invalid tuning reference evidence");
    }
    match fields.get("reference_method").map(Value::as_str) {
        Some(Some("inferred_near_concert_pitch")) if source == Some(target) => {}
        Some(Some("requested")) => {}
        None if fields.is_empty() => {}
        _ => bail!("Invalid tuning reference method"),
    }
    if final_a4.is_some_and(|hz| hz != target) {
        bail!("Verified final A4 must match the tuning target");
    }
    Ok(final_a4.is_some())
}

fn validate_tuning(tuning: &Value, source_digest: &str) -> Result<()> {
    let bundle = tuning.as_object().context("Invalid SPC tuning bundle")?;
    if bundle.keys().any(|key| !["source_sha256", "target_a4_hz", "corrections", "reference"].contains(&key.as_str()))
        || !hex(source_digest) || bundle.get("source_sha256") != Some(&json!(source_digest))
    {
        bail!("Tuning must match the catalog SPC");
    }
    let target = bundle.get("target_a4_hz").and_then(a4_hz).context("Invalid target A4 frequency")?;
    let reference_verified = bundle.get("reference").map(|value| validate_reference(value, target)).transpose()?.unwrap_or(false);
    let rules = bundle.get("corrections").and_then(Value::as_array).context("Missing tuning corrections")?;
    if rules.len() > 64 || (rules.is_empty() && !reference_verified) {
        bail!("Expected 1 to 64 SPC corrections or a verified final A4");
    }
    let mut addressed = std::collections::BTreeSet::new();
    for rule in rules {
        let rule = rule.as_object().context("Invalid tuning correction")?;
        if rule.keys().any(|key| !["version", "id", "revision", "status", "spc_sha256", "brr_sha256", "slot", "voice", "cents", "evidence"].contains(&key.as_str())) {
            bail!("Unknown tuning correction field");
        }
        let slot = rule.get("slot").and_then(Value::as_u64).filter(|slot| *slot <= 255).context("Invalid SPC sample slot")?;
        let voice = rule.get("voice").and_then(Value::as_u64).filter(|voice| (1..=8).contains(voice)).context("Invalid SPC voice")?;
        if !addressed.insert((slot, voice))
            || rule.get("spc_sha256") != Some(&json!(source_digest))
            || !rule.get("brr_sha256").and_then(Value::as_str).is_some_and(hex)
            || rule.get("version") != Some(&json!(1))
            || rule.get("status") != Some(&json!("draft"))
            || !rule.get("revision").and_then(Value::as_u64).is_some_and(|revision| (1..=u64::from(u32::MAX)).contains(&revision))
            || !rule.get("cents").and_then(Value::as_i64).is_some_and(|cents| cents != 0 && (-100..=100).contains(&cents))
            || !rule.get("id").and_then(Value::as_str).is_some_and(|id| {
                (1..=80).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            })
            || !rule.get("evidence").and_then(Value::as_str).is_some_and(|text| valid_text(text, 600))
        {
            bail!("Invalid or overlapping SPC correction");
        }
    }
    Ok(())
}

fn validate_chip_timing(timing: &Value, doc: &serde_yaml::Mapping) -> Result<()> {
    let fields = timing.as_object().context("Invalid chip timing override")?;
    if fields.keys().any(|field| !["source_sha256", "subsong", "end_ms", "fade_ms"].contains(&field.as_str())) {
        bail!("Unknown chip timing field");
    }
    let source = doc.get("content_sha256").or_else(|| doc.get("sha256"))
        .and_then(serde_yaml::Value::as_str).unwrap_or("");
    if !hex(source) || timing.get("source_sha256").and_then(Value::as_str) != Some(source) {
        bail!("Timing must match the catalog source");
    }
    let url = ["url", "path", "source"].iter().filter_map(|key| doc.get(*key)?.as_str()).find(|value| {
        value.split(['?', '#']).next().and_then(|path| path.rsplit_once('.'))
            .is_some_and(|(_, ext)| ["spc", "nsf", "nsfe", "vgm", "vgz", "gbs", "gym", "hes", "kss", "sap", "ay", "sid"]
                .iter().any(|format| ext.eq_ignore_ascii_case(format)))
    }).context("Catalog song has no standalone chip file")?;
    let selected = url.split_once('#')
        .and_then(|(_, fragment)| fragment.split('&').find_map(|field| field.strip_prefix("track=")))
        .map(|track| track.parse::<u64>().context("Invalid catalog chip subsong"))
        .transpose()?.unwrap_or(0);
    if selected > 255 || timing.get("subsong").and_then(Value::as_u64) != Some(selected) {
        bail!("Timing must match the catalog subsong");
    }
    let number = |field, low| -> Result<Option<u64>> {
        timing.get(field).map(|value| value.as_u64()
            .filter(|&value| (low..=600_000).contains(&value)).context("Invalid chip timing duration")).transpose()
    };
    let end = number("end_ms", 1)?;
    let fade = number("fade_ms", 0)?;
    if (end.is_none() && fade.is_none()) || end.zip(fade).is_some_and(|(end, fade)| fade > end) {
        bail!("The timing needs a stop or fade that fits before the end");
    }
    Ok(())
}

pub fn call(state: &AppState, op: &str, args: &Value, caller: &McpCaller) -> Result<Value> {
    let write = op == UPDATE;
    if write {
        if !caller.gateway_grant.as_ref().is_some_and(|grant| grant.allows(REPO, BRANCH, UPDATE, "music_song_config", UPDATE))
            || caller.require_role(REPO, RepoRole::Write).is_err()
        {
            bail!("authorization_required");
        }
    }
    let input: Request = serde_json::from_value(args.clone()).context("Invalid song configuration request")?;
    if input.key.is_empty() || input.key.len() > 80
        || !input.key.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        bail!("Invalid catalog song key");
    }
    let path = format!("data/{}/meta.yaml", input.key);
    let repo = git2::Repository::open_bare(state.repo_path.join(format!("{REPO}.git")))?;
    let tip = repo.find_reference(&format!("refs/heads/{BRANCH}"))?.peel_to_commit()?;
    let tree = tip.tree()?;
    let entry = tree.get_path(std::path::Path::new(&path)).context("Unknown catalog song")?;
    if entry.filemode() != i32::from(FileMode::Blob) {
        bail!("Catalog song metadata is not a regular file");
    }
    let blob = repo.find_blob(entry.id())?;
    if blob.size() > 131_072 {
        bail!("Catalog metadata is too large");
    }
    let revision = digest(blob.content());
    let mut doc: serde_yaml::Mapping = serde_yaml::from_slice(blob.content())?;
    let id_matches = doc.get("id").is_some_and(|id| {
        id.as_u64() == Some(input.track_id) || id.as_str().and_then(|s| s.parse::<u64>().ok()) == Some(input.track_id)
    });
    if input.track_id == 0 || !id_matches {
        bail!("This song key does not match the catalog track ID");
    }

    let mut saved_revision = revision.clone();
    if write {
        if input.expected_revision.as_deref() != Some(revision.as_str()) {
            bail!("song_revision_conflict");
        }
        validate_tags(&input.metadata)?;
        for (field, value) in input.metadata {
            doc.insert(serde_yaml::Value::String(field), serde_yaml::to_value(value)?);
        }
        if args.get("tuning").is_some() {
            if input.tuning.is_null() {
                doc.remove("song_tuning");
            } else {
                let source = doc.get("content_sha256").or_else(|| doc.get("sha256"))
                    .and_then(serde_yaml::Value::as_str).unwrap_or("");
                let spc = ["url", "path", "source"].iter().any(|key| {
                    doc.get(*key).and_then(serde_yaml::Value::as_str).is_some_and(|value| {
                        value.split(['?', '#']).next().is_some_and(|path| path.to_ascii_lowercase().ends_with(".spc"))
                    })
                });
                if !spc {
                    bail!("Catalog song has no standalone SPC source");
                }
                validate_tuning(&input.tuning, source)?;
                doc.insert(serde_yaml::Value::String("song_tuning".into()), serde_yaml::to_value(input.tuning)?);
            }
        }
        if args.get("chip_timing").is_some() {
            if input.chip_timing.is_null() {
                doc.remove("chip_timing");
            } else {
                validate_chip_timing(&input.chip_timing, &doc)?;
                doc.insert(serde_yaml::Value::String("chip_timing".into()), serde_yaml::to_value(input.chip_timing)?);
            }
        }
        let before: serde_yaml::Mapping = serde_yaml::from_slice(blob.content())?;
        if before != doc {
            let bytes = serde_yaml::to_string(&doc)?.into_bytes();
            saved_revision = digest(&bytes);
            write_files_to_repo_at_tip(
                state, REPO, BRANCH, &[FileChange { path, content: Some(bytes) }],
                "fix(music): update song configuration", caller.account.as_deref(), Some(tip.id()),
            )?;
        }
    }
    let metadata: serde_json::Map<String, Value> = TEXT_FIELDS.iter().filter_map(|field| {
        let value = serde_json::to_value(doc.get(*field)?).ok()?;
        Some((field.to_string(), value))
    }).collect();
    Ok(json!({
        "track_id": input.track_id, "revision": saved_revision, "metadata": metadata,
        "tuning": doc.get("song_tuning"), "chip_timing": doc.get("chip_timing"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chip_timing_matches_exact_source_and_subsong() {
        let source = "a".repeat(64);
        let doc: serde_yaml::Mapping = serde_yaml::from_str(&format!(
            "url: 'https://example.test/tune.nsf#track=2'\nsha256: {source}\n",
        )).unwrap();
        let mut timing = json!({"source_sha256":source,"subsong":2,"end_ms":90_000,"fade_ms":0});
        assert!(validate_chip_timing(&timing, &doc).is_ok());
        timing["subsong"] = json!(1);
        assert!(validate_chip_timing(&timing, &doc).is_err());
        timing["subsong"] = json!(2);
        timing["source_sha256"] = json!("b".repeat(64));
        assert!(validate_chip_timing(&timing, &doc).is_err());
        timing["source_sha256"] = json!(source);
        timing["fade_ms"] = json!(95_000);
        assert!(validate_chip_timing(&timing, &doc).is_err());
    }

    #[test]
    fn detects_wrong_source_and_duplicate_voice_slots() {
        let source = "a".repeat(64);
        let rule = json!({"version":1,"revision":1,"id":"test","status":"draft","spc_sha256":source,
            "brr_sha256":"b".repeat(64),"slot":2,"voice":8,"cents":-15,"evidence":"synthetic"});
        let mut tuning = json!({"target_a4_hz":440,"source_sha256":source,"corrections":[rule]});
        assert!(validate_tuning(&tuning, &source).is_ok());
        assert!(validate_tuning(&tuning, &"d".repeat(64)).is_err());
        tuning["corrections"].as_array_mut().unwrap().push(rule);
        assert!(validate_tuning(&tuning, &source).is_err());
    }

    #[test]
    fn accepts_fractional_reference_metadata_and_rejects_unverified_empty_bundles() {
        let source = "a".repeat(64);
        let mut tuning = json!({
            "target_a4_hz":437.8,"source_sha256":source,"corrections":[],
            "reference":{"source_a4_hz":437.8,"final_a4_hz":437.8,
                "reference_method":"inferred_near_concert_pitch",
                "reference_support_samples":2,"reference_total_samples":3}
        });
        assert!(validate_tuning(&tuning, &source).is_ok());
        tuning["reference"]["final_a4_hz"] = json!(440);
        assert!(validate_tuning(&tuning, &source).is_err());
        tuning["reference"].as_object_mut().unwrap().remove("final_a4_hz");
        assert!(validate_tuning(&tuning, &source).is_err());
    }

    #[test]
    fn rejects_non_metadata_and_invalid_titles() {
        assert!(validate_tags(json!({"title":"Fixture","genres":["Ambient"]}).as_object().unwrap()).is_ok());
        assert!(validate_tags(json!({"title":""}).as_object().unwrap()).is_err());
        assert!(validate_tags(json!({"content_sha256":"replace"}).as_object().unwrap()).is_err());
    }
}
