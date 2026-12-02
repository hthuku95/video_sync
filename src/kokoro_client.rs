//! Kokoro-82M TTS client.
//!
//! Default narration provider. It talks to either the in-worker ONNX sidecar
//! (`KOKORO_SIDECAR=1`, `http://127.0.0.1:8765`) or a standalone Kokoro
//! service (`KOKORO_SERVICE_URL`). The service returns WAV; the narration
//! pipeline concatenates the lines with ffmpeg and muxes the result.
//!
//! Provider order in `synthesize_narration_line`:
//! Kokoro -> Gemini 2.5 Flash TTS -> VibeVoice -> keyless.

use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone)]
pub struct KokoroClient {
    client: Client,
    pub base_url: String,
}

impl KokoroClient {
    /// Build from deployment env. `KOKORO_SIDECAR=1` takes precedence so the
    /// worker can use the in-container sidecar without another Render service.
    pub fn from_env() -> Option<Self> {
        if std::env::var("KOKORO_SIDECAR").as_deref() == Ok("1") {
            tracing::info!("🎙️ Kokoro TTS sidecar enabled at http://127.0.0.1:8765");
            return Some(Self::new("http://127.0.0.1:8765".to_string()));
        }
        match std::env::var("KOKORO_SERVICE_URL") {
            Ok(url) if !url.trim().is_empty() => {
                tracing::info!("🎙️ Kokoro TTS service: {}", url);
                Some(Self::new(url))
            }
            _ => None,
        }
    }

    pub fn new(base_url: String) -> Self {
        let client = Client::builder()
            // First call loads the model in the sidecar; later calls are fast.
            .timeout(Duration::from_secs(180))
            .build()
            .unwrap_or_default();
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    pub async fn health(&self) -> Result<Value, String> {
        let resp = self
            .client
            .get(format!("{}/health", self.base_url))
            .send()
            .await
            .map_err(|e| format!("Kokoro health request failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Kokoro health {status}: {body}"));
        }
        resp.json()
            .await
            .map_err(|e| format!("Kokoro health parse failed: {e}"))
    }

    pub async fn synthesize(&self, text: &str, voice: &str, speed: f32) -> Result<Vec<u8>, String> {
        let (voice, lang) = kokoro_voice_and_lang(voice);
        let resp = self
            .client
            .post(format!("{}/tts", self.base_url))
            .json(&json!({
                "text": text,
                "voice": voice,
                "speed": speed,
                "lang": lang,
            }))
            .send()
            .await
            .map_err(|e| format!("Kokoro request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "Kokoro TTS {status}: {}",
                body.chars().take(300).collect::<String>()
            ));
        }

        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Kokoro body failed: {e}"))?;
        if bytes.len() < 1_000 {
            return Err(format!("Kokoro returned only {} bytes", bytes.len()));
        }
        Ok(bytes.to_vec())
    }
}

/// Map the tool's friendly voice names to Kokoro voice + language.
/// `Emma` is the prompt voice; Kokoro's British `bf_emma` is the closest match.
pub fn kokoro_voice_and_lang(voice: &str) -> (&'static str, &'static str) {
    let v = voice.to_ascii_lowercase();
    if v.contains("emma") || v.contains("british") || v.contains("uk") || v.contains("gb") {
        ("bf_emma", "en-gb")
    } else if v.contains("bella") {
        ("af_bella", "en-us")
    } else if v.contains("heart") || v.contains("female") || v.contains("woman") {
        ("af_heart", "en-us")
    } else if v.contains("michael") || v.contains("male") || v.contains("man") {
        ("am_michael", "en-us")
    } else {
        ("bf_emma", "en-gb")
    }
}
