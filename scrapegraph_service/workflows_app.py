"""Render Workflows entrypoint.

Deploy as a Render Workflow service:
  build: pip install -r requirements.txt && playwright install --with-deps chromium
  start: python workflows_app.py

Task slug: <workflow-slug>/extract_site_profile
"""

from __future__ import annotations

import os
import sys

from render import TaskContext, Workflows

from core import extract_site_profile_core


app = Workflows()


@app.task(
    name="extract_site_profile",
    plan=os.getenv("SCRAPEGRAPH_TASK_PLAN", "2c-4g"),
    timeout_seconds=int(os.getenv("SCRAPEGRAPH_TASK_TIMEOUT_SECS", "900")),
)
def extract_site_profile_task(
    ctx: TaskContext,
    url: str,
    max_pages: int = 12,
    force: bool = False,
) -> dict:
    print(
        f"[extract_site_profile] url={url!r} max_pages={max_pages} "
        f"force={force}",
        flush=True,
    )
    result = extract_site_profile_core(url, max_pages=max_pages, force=force)
    profile = result.get("profile") or {}
    print(
        "[extract_site_profile] "
        f"pages={len(result.get('pages', []))} "
        f"fallback={result.get('fallback')} "
        f"elapsed_ms={result.get('elapsed_ms')} "
        f"site={profile.get('site_name')!r}",
        flush=True,
    )
    return result


if __name__ == "__main__":
    try:
        app.start()
    except KeyboardInterrupt:
        sys.exit(0)
