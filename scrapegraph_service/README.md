# VideoSync ScrapeGraph service

A small wrapper around ScrapeGraphAI that produces a factual `SiteProfile` for
a prospect website. It is designed to be called from the Rust app.

**Current deployment:** the Render Workflow build failed because Render's
native Python build cannot install Chromium's OS packages. The service is
deployed as the Docker **private service** `videosync-scrapegraph`
(`srv-dcahrfdg1s2s73b63i5g`, Frankfurt, `2c-4g`), reachable at
`http://videosync-scrapegraph:10000`.

The upstream library is MIT licensed and cloned for audit at
`VideoSyncIntegrations/scrapegraph-ai`; this service pins the PyPI package and
does not vendor the clone.

## Why this shape

- `SmartScraperMultiLiteGraph` fetches 8–12 priority pages in parallel, parses
  them, and makes **one** merged structured LLM call.
- The model is a `ChatOpenAI` instance pointed at NIM's OpenAI-compatible API.
  ScrapeGraphAI's `MergeAnswersNode` applies `with_structured_output` for
  `ChatOpenAI`, unlike `ChatNVIDIA`.
- The model token limit is explicit; ScrapeGraphAI otherwise defaults unknown
  models to 8192 tokens.
- Discovery is deterministic: `sitemap.xml` + homepage navigation, prioritised
  by `/features`, `/pricing`, `/about`, `/contact`, etc. It does not take the
  first N alphabetical links.
- Browserbase is **not** required. The service uses local Playwright/Chromium.
  Browserbase billing is currently unreliable; do not put it on the critical
  path.

## Render Workflow deployment

The Blueprint entry is in the repo root `render.yaml`:

```yaml
- type: workflow
  name: videosync-scrapegraph
  slug: videosync-scrapegraph
  runtime: python
  region: frankfurt
  rootDir: ./scrapegraph_service
  buildCommand: pip install -r requirements.txt && playwright install --with-deps chromium
  startCommand: python workflows_app.py
```

Set these environment variables on the workflow service:

| Key | Value |
|---|---|
| `PYTHON_VERSION` | `3.12.3` |
| `NVIDIA_API_KEY` | NIM API key |
| `NVIDIA_NIM_MODEL` | `nvidia/nemotron-3-ultra-550b-a55b` |
| `NVIDIA_NIM_MODEL_TOKENS` | `1000000` |
| `SCRAPEGRAPH_TASK_PLAN` | `2c-4g` |
| `SCRAPEGRAPH_TASK_TIMEOUT_SECS` | `900` |
| `SCRAPEGRAPH_PAGE_CONCURRENCY` | `3` |

The service exposes both modes:

- `POST /v1/profile` → factual `SiteProfile` for a business/prospect site.
- `POST /v1/research` → factual `ResearchProfile` for education/topic sources.

The Workflow task slugs (if the workflow build is revived) are:

```text
videosync-scrapegraph/extract_site_profile
videosync-scrapegraph/extract_web_research
```

Trigger from the Rust app:

```http
POST https://api.render.com/v1/task-runs
Authorization: Bearer $RENDER_API_KEY
Content-Type: application/json

{
  "task": "videosync-scrapegraph/extract_site_profile",
  "input": {
    "url": "https://prospect.example",
    "max_pages": 12,
    "force": false
  },
  "idempotencyKey": "site-profile:<sha256>"
}
```

Poll:

```http
GET https://api.render.com/v1/task-runs/{taskRunId}
Authorization: Bearer $RENDER_API_KEY
```

Success is `succeeded`/`completed`; the profile is `results[0]`.

If the build step `playwright install --with-deps chromium` fails on Render's
native Python image, switch to the Docker private-service fallback below.

## Docker private-service fallback

If the workflow build cannot install Chromium:

```bash
docker build -t videosync-scrapegraph ./scrapegraph_service
docker run --rm -p 10000:10000 \
  -e NVIDIA_API_KEY=... \
  -e NVIDIA_NIM_MODEL=nvidia/nemotron-3-ultra-550b-a55b \
  -e NVIDIA_NIM_MODEL_TOKENS=1000000 \
  -e SCRAPEGRAPH_PAGE_CONCURRENCY=3 \
  -e SCRAPEGRAPH_SERVICE_TOKEN=... \
  videosync-scrapegraph
```

Deploy as a Render Private Service (`type: pserv`) from `Dockerfile`, region
`frankfurt`, 2 GB RAM minimum, and bind `PORT=10000`. The Rust API calls it over
the private network:

```http
POST http://<private-service>:10000/v1/profile
X-API-Key: $SCRAPEGRAPH_SERVICE_TOKEN
Content-Type: application/json

{"url":"https://prospect.example","max_pages":12}
```

`GET /health` is available for Render health checks. Render allows HTTP
responses up to 100 minutes, so a 2–3 minute scrape is fine.

## Local tests

```bash
cd scrapegraph_service
python3 -m venv .venv
. .venv/bin/activate
pip install -r requirements-dev.txt
pytest -q
```

The discovery tests do not need Chromium or NIM.

To test the full workflow locally, you need Chromium, NIM credentials and the
Render SDK:

```bash
export NVIDIA_API_KEY=...
export NVIDIA_NIM_MODEL=nvidia/nemotron-3-ultra-550b-a55b
export NVIDIA_NIM_MODEL_TOKENS=1000000
export SCRAPEGRAPH_PAGE_CONCURRENCY=3
python workflows_app.py
```

`SCRAPEGRAPH_ALLOW_PRIVATE=1` is only for local tests; never set it in
production.
