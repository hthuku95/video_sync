"""Optional FastAPI private-service fallback.

The primary deployment is Render Workflows (`workflows_app.py`). If Chromium
cannot be installed in Render's native Python workflow build, run this service
from `Dockerfile` as a private service instead.
"""

from __future__ import annotations

import os
import secrets

from fastapi import FastAPI, Header, HTTPException
from pydantic import BaseModel, Field

from core import extract_site_profile_core

app = FastAPI(title="VideoSync ScrapeGraph Service", version="1.0.0")


class ProfileRequest(BaseModel):
    url: str = Field(..., min_length=4)
    max_pages: int = Field(default=12, ge=1, le=20)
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
        return extract_site_profile_core(
            body.url,
            max_pages=body.max_pages,
            force=body.force,
        )
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    except Exception as exc:  # noqa: BLE001 - expose a bounded service error
        raise HTTPException(
            status_code=502,
            detail=f"profile extraction failed: {type(exc).__name__}: {exc}",
        ) from exc
