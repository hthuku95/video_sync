//! Gemini 2.5 Flash TTS — second narration provider after Kokoro.
//!
//! The old `generate_text_to_speech` tool wrote the raw PCM payload straight to
//! a `.wav`/`.mp3` path, which ffprobe could not read reliably. This helper
//! wraps the PCM in a real RIFF/WAVE header and adds a warm narration style.

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

const DEFAULT_MODEL: &str = "gemini-2.5-flash-preview-tts";
const DEFAULT_VOICE: &str = "Aoede";

pub async fn synthesize(api_key: &str, text: &str, voice: &str) -> Result<Vec<u8>, String> {
    if api_key.trim().is_empty() {
        return Err("Gemini TTS: GEMINI_API_KEY is empty".to_string());
    }
    let text = text.trim();
    if text.is_empty() {
        return Err("Gemini TTS: empty text".to_string());
    }

    let model = std::env::var("GEMINI_TTS_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string());
    let voice_name = std::env::var("GEMINI_TTS_VOICE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| gemini_voice(voice).to_string());

    // Gemini TTS is prompt-steerable; ask for a natural read rather than the
    // flat announcer cadence that made the old narration sound synthetic.
    let styled = format!(
        "Read the following narration in a warm, conversational, natural voice. \
         Use natural pauses and a slight smile; do not sound like a commercial announcer. \
         Keep the pacing unhurried and human.\n\n{text}"
    );

    let body = json!({
        "contents": [{
            "parts": [{ "text": styled }],
            "role": "user"
        }],
        "generationConfig": {
            "response_modalities": ["AUDIO"],
            "speech_config": {
                "voice_config": {
                    "prebuilt_voice_config": { "voice_name": voice_name }
                }
            }
        }
    });

    let client = Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| format!("Gemini TTS client: {e}"))?;
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
        model, api_key
    );

    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Gemini TTS request failed: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!(
            "Gemini TTS {status}: {}",
            body.chars().take(400).collect::<String>()
        ));
    }

    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("Gemini TTS parse failed: {e}"))?;

    let inline = json["candidates"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
        .and_then(|parts| parts.iter().find_map(|p| p.get("inlineData")))
        .ok_or_else(|| "Gemini TTS: no inlineData audio in response".to_string())?;

    let data = inline["data"]
        .as_str()
        .ok_or_else(|| "Gemini TTS: inlineData.data missing".to_string())?;
    let pcm = BASE64_STANDARD
        .decode(data)
        .map_err(|e| format!("Gemini TTS base64 decode failed: {e}"))?;
    if pcm.len() < 1_000 {
        return Err(format!("Gemini TTS returned only {} bytes", pcm.len()));
    }

    let mime = inline["mimeType"]
        .as_str()
        .unwrap_or("audio/L16;rate=24000");
    let sample_rate = parse_rate(mime).unwrap_or(24_000);
    Ok(pcm_to_wav(&pcm, sample_rate, 1, 16))
}

fn gemini_voice(voice: &str) -> &'static str {
    let v = voice.to_ascii_lowercase();
    if v.contains("male") || v.contains("man") {
        "Kore"
    } else if v.contains("neutral") {
        "Puck"
    } else if v.contains("emma") || v.contains("female") || v.contains("woman") {
        "Aoede"
    } else {
        DEFAULT_VOICE
    }
}

fn parse_rate(mime: &str) -> Option<u32> {
    mime.split(';')
        .find_map(|part| part.trim().strip_prefix("rate="))
        .and_then(|r| r.parse::<u32>().ok())
}

fn pcm_to_wav(pcm: &[u8], sample_rate: u32, channels: u16, bits: u16) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let block_align = channels * (bits / 8);
    let byte_rate = sample_rate * block_align as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}
