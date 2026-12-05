//! Music provider fallback chain.
//!
//! ElevenLabs Music is paid-only (free accounts get HTTP 402
//! `paid_plan_required`). This module keeps the pipeline working by walking a
//! chain of model-selectable providers:
//!
//! 1. ElevenLabs Music (if the account is paid)
//! 2. ACE-Step 1.5 via fal (Apache-2.0, commercial, generative)
//! 3. Stable Audio via Stability (commercial, generative)
//! 4. Jamendo (CC catalog, client id)
//! 5. Openverse (CC catalog, keyless)
//! 6. Local CC-BY music_library beds
//!
//! Every provider returns bytes; the caller writes/uploads them. CC providers
//! return an attribution string that the delivery page can display.

use serde_json::Value;
use std::time::Duration;

pub struct MusicAsset {
    pub bytes: Vec<u8>,
    pub provider: String,
    pub attribution: Option<String>,
}

fn env_key(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

async fn download(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?.to_vec();
    if bytes.len() < 1_000 {
        return None;
    }
    Some(bytes)
}

pub async fn generate_music_chain(
    state: &crate::AppState,
    prompt: &str,
    duration_seconds: f64,
) -> Result<MusicAsset, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| format!("music HTTP client: {e}"))?;

    // 1) ElevenLabs Music (paid plans only).
    if let Some(el) = state.elevenlabs_client.as_ref() {
        match el
            .compose_music(prompt, (duration_seconds * 1000.0) as u32)
            .await
        {
            Ok(bytes) if bytes.len() >= 1_000 => {
                return Ok(MusicAsset {
                    bytes,
                    provider: "ElevenLabs Music".to_string(),
                    attribution: None,
                });
            }
            Ok(bytes) => tracing::warn!("ElevenLabs music returned only {} bytes", bytes.len()),
            Err(e) => tracing::warn!("ElevenLabs music unavailable: {e}"),
        }
    }

    // 2) ACE-Step 1.5 via fal (Apache-2.0, commercial).
    if let Some(key) = env_key("FAL_KEY") {
        match try_fal_ace_step(&client, &key, prompt, duration_seconds).await {
            Some(Ok(asset)) => return Ok(asset),
            Some(Err(e)) => tracing::warn!("ACE-Step/fal failed: {e}"),
            None => {}
        }
    }

    // 3) Stable Audio via Stability (commercial).
    if let Some(key) = env_key("STABILITY_API_KEY") {
        match try_stable_audio(&client, &key, prompt, duration_seconds).await {
            Some(Ok(asset)) => return Ok(asset),
            Some(Err(e)) => tracing::warn!("Stable Audio failed: {e}"),
            None => {}
        }
    }

    // 4) Jamendo CC catalog (free client id).
    if let Some(client_id) = env_key("JAMENDO_CLIENT_ID") {
        match try_jamendo(&client, &client_id, prompt).await {
            Some(Ok(asset)) => return Ok(asset),
            Some(Err(e)) => tracing::warn!("Jamendo failed: {e}"),
            None => {}
        }
    }

    // 5) Openverse CC catalog (keyless).
    match try_openverse(&client, prompt).await {
        Some(Ok(asset)) => return Ok(asset),
        Some(Err(e)) => tracing::warn!("Openverse failed: {e}"),
        None => {}
    }

    // 6) Local CC-BY music library.
    if let Some(asset) = local_bed(prompt) {
        return asset;
    }

    Err("all music providers unavailable (ElevenLabs paid plan, no ACE-Step/Stable/Jamendo key, Openverse/local failed)".to_string())
}

async fn try_fal_ace_step(
    client: &reqwest::Client,
    key: &str,
    prompt: &str,
    duration_seconds: f64,
) -> Option<Result<MusicAsset, String>> {
    let resp = client
        .post("https://fal.run/fal-ai/ace-step")
        .header("Authorization", format!("Key {key}"))
        .json(&serde_json::json!({
            "prompt": prompt,
            "duration": duration_seconds.max(10.0).min(240.0),
        }))
        .send()
        .await
        .ok()?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Some(Err(format!("ACE-Step/fal {status}: {body}")));
    }
    let json: Value = resp.json().await.ok()?;
    let url = json["audio"]["url"]
        .as_str()
        .or_else(|| json["audio_url"].as_str())
        .or_else(|| json["url"].as_str())?;
    let bytes = download(client, url).await?;
    Some(Ok(MusicAsset {
        bytes,
        provider: "ACE-Step 1.5 (fal)".to_string(),
        attribution: Some("ACE-Step 1.5 (Apache-2.0)".to_string()),
    }))
}

async fn try_stable_audio(
    client: &reqwest::Client,
    key: &str,
    prompt: &str,
    duration_seconds: f64,
) -> Option<Result<MusicAsset, String>> {
    let form = reqwest::multipart::Form::new()
        .text("prompt", prompt.to_string())
        .text(
            "duration",
            format!("{:.0}", duration_seconds.max(10.0).min(190.0)),
        )
        .text("output_format", "mp3");
    let resp = client
        .post("https://api.stability.ai/v2beta/audio/stable-audio-2/text-to-audio")
        .header("Authorization", format!("Bearer {key}"))
        .multipart(form)
        .send()
        .await
        .ok()?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Some(Err(format!("Stable Audio {status}: {body}")));
    }
    let bytes = resp.bytes().await.ok()?.to_vec();
    if bytes.len() < 1_000 {
        return Some(Err("Stable Audio returned short audio".to_string()));
    }
    Some(Ok(MusicAsset {
        bytes,
        provider: "Stable Audio (Stability)".to_string(),
        attribution: None,
    }))
}

async fn try_jamendo(
    client: &reqwest::Client,
    client_id: &str,
    prompt: &str,
) -> Option<Result<MusicAsset, String>> {
    let mut url = reqwest::Url::parse("https://api.jamendo.com/v3.0/tracks/").ok()?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("format", "json")
        .append_pair("limit", "5")
        .append_pair("fuzzytags", prompt)
        .append_pair("audioformat", "mp32")
        .append_pair("include", "licenses");
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return Some(Err(format!("Jamendo {}", resp.status())));
    }
    let json: Value = resp.json().await.ok()?;
    let track = json["results"].as_array()?.first()?;
    let audio = track["audio"]
        .as_str()
        .or_else(|| track["audiodownload"].as_str())?;
    let bytes = download(client, audio).await?;
    let artist = track["artist_name"].as_str().unwrap_or("Jamendo artist");
    let license = track["license_ccurl"]
        .as_str()
        .or_else(|| track["license"].as_str())
        .unwrap_or("CC");
    Some(Ok(MusicAsset {
        bytes,
        provider: "Jamendo (CC)".to_string(),
        attribution: Some(format!("{artist} — {license}")),
    }))
}

async fn try_openverse(
    client: &reqwest::Client,
    prompt: &str,
) -> Option<Result<MusicAsset, String>> {
    let mut url = reqwest::Url::parse("https://api.openverse.org/v1/audio/").ok()?;
    url.query_pairs_mut()
        .append_pair("q", prompt)
        .append_pair("license", "cc0,by")
        .append_pair("page_size", "5");
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return Some(Err(format!("Openverse {}", resp.status())));
    }
    let json: Value = resp.json().await.ok()?;
    let track = json["results"].as_array()?.first()?;
    let audio = track["url"].as_str()?;
    let bytes = download(client, audio).await?;
    let attribution = track["attribution"].as_str().map(str::to_string);
    Some(Ok(MusicAsset {
        bytes,
        provider: "Openverse (CC)".to_string(),
        attribution,
    }))
}

fn local_bed(prompt: &str) -> Option<Result<MusicAsset, String>> {
    let bed = match crate::services::music_bed::pick_music_bed(prompt) {
        Some(bed) => bed.to_string(),
        None => crate::services::music_bed::list_music_beds()
            .into_iter()
            .next()?,
    };
    let path = format!("{}/{}", crate::services::music_bed::MUSIC_LIBRARY_DIR, bed);
    match std::fs::read(&path) {
        Ok(bytes) if bytes.len() >= 1_000 => Some(Ok(MusicAsset {
            bytes,
            provider: "Local CC-BY music library".to_string(),
            attribution: Some("Music by Kevin MacLeod (incompetech.com), CC BY 4.0".to_string()),
        })),
        Ok(bytes) => Some(Err(format!(
            "local bed {path} returned only {} bytes",
            bytes.len()
        ))),
        Err(e) => Some(Err(format!("local bed {path}: {e}"))),
    }
}
