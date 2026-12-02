"""Kokoro-82M TTS sidecar.

Runs on CPU inside the worker container. The Rust narration tool calls
`POST /tts` for each line. The default voice is `bf_emma` (the "Emma" voice
used by the prompts); `af_heart` is available for an American read.

The model is Apache-2.0 and the kokoro-onnx runtime is MIT, so this is the
free/permissive default. Gemini 2.5 Flash TTS is the fallback in Rust, then
VibeVoice, then the keyless provider.
"""

import io
import os

import soundfile as sf
from fastapi import FastAPI, HTTPException
from fastapi.responses import Response
from kokoro_onnx import Kokoro
from pydantic import BaseModel

MODEL_PATH = os.getenv("KOKORO_MODEL", "/app/kokoro-v1.0.onnx")
VOICES_PATH = os.getenv("KOKORO_VOICES", "/app/voices-v1.0.bin")
DEFAULT_VOICE = os.getenv("KOKORO_DEFAULT_VOICE", "bf_emma")
DEFAULT_LANG = os.getenv("KOKORO_DEFAULT_LANG", "en-gb")
PORT = int(os.getenv("KOKORO_PORT", "8765"))

app = FastAPI(title="Kokoro TTS", version="1.0")
kokoro = Kokoro(MODEL_PATH, VOICES_PATH)


class TTSRequest(BaseModel):
    text: str
    voice: str = DEFAULT_VOICE
    speed: float = 1.0
    lang: str = DEFAULT_LANG


@app.get("/health")
def health():
    return {
        "ok": True,
        "engine": "kokoro-82m",
        "model": os.path.basename(MODEL_PATH),
        "voices": os.path.basename(VOICES_PATH),
        "default_voice": DEFAULT_VOICE,
        "default_lang": DEFAULT_LANG,
    }


@app.post("/tts")
def tts(req: TTSRequest):
    text = req.text.strip()
    if not text:
        raise HTTPException(status_code=400, detail="text is empty")
    if len(text) > 2000:
        text = text[:2000]
    speed = min(max(req.speed, 0.6), 1.5)
    try:
        samples, sample_rate = kokoro.create(
            text,
            voice=req.voice or DEFAULT_VOICE,
            speed=speed,
            lang=req.lang or DEFAULT_LANG,
        )
    except Exception as exc:  # noqa: BLE001 - report provider failure to Rust
        raise HTTPException(status_code=500, detail=f"kokoro: {exc}") from exc

    buf = io.BytesIO()
    sf.write(buf, samples, sample_rate, format="WAV", subtype="PCM_16")
    return Response(content=buf.getvalue(), media_type="audio/wav")


if __name__ == "__main__":
    import uvicorn

    uvicorn.run(app, host="0.0.0.0", port=PORT, log_level="info")
