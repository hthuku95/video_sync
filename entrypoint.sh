#!/bin/bash
set -e

if [ -n "$S3_ENV_FILE" ]; then
    echo "entrypoint: downloading env file from $S3_ENV_FILE"
    AWS_PAGER="" aws s3 cp "$S3_ENV_FILE" /app/.env --sse AES256 2>&1
    RC=$?
    if [ $RC -eq 0 ]; then
        echo "entrypoint: env file downloaded successfully"
    else
        echo "entrypoint: FAILED to download env file (exit code $RC)"
        echo "entrypoint: checking AWS credentials..."
        AWS_PAGER="" aws sts get-caller-identity 2>&1 || echo "entrypoint: no valid credentials"
    fi
fi

if [ -f /app/.env ]; then
    echo "entrypoint: loading /app/.env"
    set -a
    . /app/.env
    set +a
    echo "entrypoint: DATABASE_URL=${DATABASE_URL:+SET (${DATABASE_URL:0:30}...)}${DATABASE_URL:-NOT SET}"
    echo "entrypoint: GEMINI_API_KEY=${GEMINI_API_KEY:+SET (${GEMINI_API_KEY:0:15}...)}${GEMINI_API_KEY:-NOT SET}"
    echo "entrypoint: R2_BUCKET=${R2_BUCKET:-NOT SET}"
else
    echo "entrypoint: /app/.env NOT FOUND"
fi

if [ "$BATCH_MODE" = "true" ]; then
    echo "entrypoint: BATCH_MODE=true - processing one SQS message"
fi

# Kokoro-82M TTS sidecar. Only the worker that sets KOKORO_SIDECAR=1 starts it;
# the API/education containers keep the same image without the model memory.
if [ "$KOKORO_SIDECAR" = "1" ]; then
    export OMP_NUM_THREADS="${KOKORO_THREADS:-1}"
    export ORT_NUM_THREADS="${KOKORO_THREADS:-1}"
    echo "entrypoint: starting Kokoro TTS sidecar on 127.0.0.1:8765 (threads=$OMP_NUM_THREADS)"
    python3 /app/kokoro_server.py 2>&1 | tee -a /tmp/kokoro.log &
    KOKORO_PID=$!
    for _ in $(seq 1 90); do
        if curl -sf http://127.0.0.1:8765/health >/dev/null 2>&1; then
            echo "entrypoint: Kokoro ready (pid $KOKORO_PID)"
            break
        fi
        sleep 1
    done
    if curl -sf http://127.0.0.1:8765/health >/dev/null 2>&1; then
        t0=$(date +%s%3N)
        curl -sS -X POST http://127.0.0.1:8765/tts \
            -H 'Content-Type: application/json' \
            -d '{"text":"Kokoro voice check. This is the default narration voice.","voice":"bf_emma","speed":1.0,"lang":"en-gb"}' \
            -o /tmp/kokoro_selftest.wav
        rc=$?
        t1=$(date +%s%3N)
        bytes=$(wc -c < /tmp/kokoro_selftest.wav 2>/dev/null || echo 0)
        echo "entrypoint: Kokoro self-test rc=$rc bytes=$bytes ms=$((t1-t0))"
    else
        echo "entrypoint: WARNING Kokoro did not become ready; see /tmp/kokoro.log"
    fi
fi

exec "$@"
