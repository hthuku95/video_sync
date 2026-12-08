"""Optional FastAPI private-service fallback.

The primary deployment is Render Workflows (`workflows_app.py`). If Chromium
cannot be installed in Render's native Python workflow build, run this service
from `Dockerfile` as a private service instead.
"""

from __future__ import annotations

import json
import os
import secrets

from fastapi import FastAPI, Header, HTTPException
from pydantic import BaseModel, Field

from core import extract_contacts_core, extract_site_profile_core, extract_web_research_core

app = FastAPI(title="VideoSync ScrapeGraph Service", version="1.0.0")


class ProfileRequest(BaseModel):
    url: str = Field(..., min_length=4)
    max_pages: int = Field(default=12, ge=1, le=20)
    force: bool = False


class ResearchRequest(BaseModel):
    url: str = Field(..., min_length=4)
    topic: str = ""
    max_pages: int = Field(default=8, ge=1, le=20)
    force: bool = False


class EnrichRequest(BaseModel):
    url: str = Field(..., min_length=4)
    max_pages: int = Field(default=8, ge=1, le=12)
    force: bool = False


def _check_token(token: str | None) -> None:
    expected = os.getenv("SCRAPEGRAPH_SERVICE_TOKEN", "").strip()
    if not expected:
        return
    if not token or not secrets.compare_digest(token, expected):
        raise HTTPException(status_code=401, detail="invalid service token")


@app.get("/health")
def health() -> dict:
    return {"status": "ok", "service": "scrapegraph"}


@app.post("/v1/profile")
def profile(
    body: ProfileRequest,
    x_api_key: str | None = Header(default=None),
) -> dict:
    _check_token(x_api_key)
    try:
        result = extract_site_profile_core(
            body.url,
            max_pages=body.max_pages,
            force=body.force,
        )
        profile = result.get("profile") or {}
        print(
            "[scrapegraph] "
            + json.dumps(
                {
                    "url": result.get("url"),
                    "pages": result.get("pages"),
                    "site_name": profile.get("site_name"),
                    "tagline": profile.get("tagline"),
                    "features": [
                        f.get("name") for f in profile.get("features", [])
                    ],
                    "pricing": profile.get("pricing"),
                    "cta": profile.get("cta"),
                    "warnings": profile.get("warnings"),
                    "fallback": result.get("fallback"),
                    "elapsed_ms": result.get("elapsed_ms"),
                },
                ensure_ascii=False,
            ),
            flush=True,
        )
        return result
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    except Exception as exc:  # noqa: BLE001 - expose a bounded service error
        raise HTTPException(
            status_code=502,
            detail=f"profile extraction failed: {type(exc).__name__}: {exc}",
        ) from exc


@app.post("/v1/research")
def research(
    body: ResearchRequest,
    x_api_key: str | None = Header(default=None),
) -> dict:
    _check_token(x_api_key)
    try:
        result = extract_web_research_core(
            body.url,
            max_pages=body.max_pages,
            topic=body.topic,
            force=body.force,
        )
        profile = result.get("profile") or {}
        print(
            "[scrapegraph] "
            + json.dumps(
                {
                    "mode": "research",
                    "url": result.get("url"),
                    "pages": result.get("pages"),
                    "topic": profile.get("topic"),
                    "summary": (profile.get("summary") or "")[:300],
                    "key_facts": len(profile.get("key_facts", [])),
                    "timeline": len(profile.get("timeline", [])),
                    "statistics": len(profile.get("statistics", [])),
                    "fallback": result.get("fallback"),
                    "elapsed_ms": result.get("elapsed_ms"),
                },
                ensure_ascii=False,
            ),
            flush=True,
        )
        return result
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    except Exception as exc:  # noqa: BLE001 - expose a bounded service error
        raise HTTPException(
            status_code=502,
            detail=f"research extraction failed: {type(exc).__name__}: {exc}",
        ) from exc


@app.post("/v1/enrich")
def enrich(
    body: EnrichRequest,
    x_api_key: str | None = Header(default=None),
) -> dict:
    _check_token(x_api_key)
    try:
        result = extract_contacts_core(
            body.url,
            max_pages=body.max_pages,
            force=body.force,
        )
        profile = result.get("profile") or {}
        print(
            "[scrapegraph] "
            + json.dumps(
                {
                    "mode": "enrich",
                    "url": result.get("url"),
                    "emails": len(profile.get("public_emails", [])),
                    "socials": len(profile.get("socials", [])),
                    "contact_form": bool(profile.get("contact_form_url")),
                    "fallback": result.get("fallback"),
                    "elapsed_ms": result.get("elapsed_ms"),
                },
                ensure_ascii=False,
            ),
            flush=True,
        )
        return result
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    except Exception as exc:  # noqa: BLE001 - expose a bounded service error
        raise HTTPException(
            status_code=502,
            detail=f"contact enrichment failed: {type(exc).__name__}: {exc}",
        ) from exc
