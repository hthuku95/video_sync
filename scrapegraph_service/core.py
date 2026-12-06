"""Site-profile extraction core shared by the workflow and HTTP fallback."""

from __future__ import annotations

import json
import logging
import os
import time
from typing import Any

from scrapegraphai.graphs import SmartScraperGraph, SmartScraperMultiLiteGraph
from scrapegraphai.nodes import graph_iterator_node

from config import graph_config, nim_model_name
from discovery import discover_urls, normalize_base_url
from prompt import PROMPT_VERSION, SITE_PROFILE_PROMPT
from schema import SiteProfile

logger = logging.getLogger(__name__)

# The upstream default is 16 concurrent page graphs. Each one launches a
# Chromium instance, so 16 would OOM a 4 GB task. Keep this bounded.
graph_iterator_node.DEFAULT_BATCHSIZE = max(
    1, int(os.getenv("SCRAPEGRAPH_PAGE_CONCURRENCY", "3"))
)


def _coerce_profile(result: Any) -> dict:
    if isinstance(result, SiteProfile):
        return result.model_dump()
    if isinstance(result, dict):
        return result
    if isinstance(result, str):
        parsed = json.loads(result)
        if isinstance(parsed, dict):
            return parsed
    raise ValueError(f"unexpected graph result type: {type(result).__name__}")


def _normalize_profile(profile: dict, pages: list[str], warnings: list[str]) -> dict:
    validated = SiteProfile.model_validate(profile).model_dump()
    validated["source_urls"] = pages
    existing = validated.get("warnings") or []
    validated["warnings"] = list(dict.fromkeys([*warnings, *existing]))
    return validated


def extract_site_profile_core(
    url: str,
    max_pages: int = 12,
    force: bool = False,
) -> dict:
    """Discover priority pages, then extract one factual SiteProfile.

    ``force`` is accepted for API symmetry; caching lives in the Rust caller.
    """
    started = time.monotonic()
    base = normalize_base_url(url)
    pages = discover_urls(base, max_pages=max_pages)
    if not pages:
        pages = [base]

    warnings: list[str] = []
    fallback = False
    result: Any = None

    try:
        graph = SmartScraperMultiLiteGraph(
            prompt=SITE_PROFILE_PROMPT,
            source=pages,
            config=graph_config(),
            schema=SiteProfile,
        )
        result = graph.run()
    except Exception as exc:  # noqa: BLE001 - retry narrows the failure
        logger.warning("multi-page profile extraction failed: %s", exc)
        warnings.append(f"multi-page extraction failed: {exc}")

        try:
            graph = SmartScraperGraph(
                prompt=SITE_PROFILE_PROMPT,
                source=base,
                config=graph_config(),
                schema=SiteProfile,
            )
            result = graph.run()
            pages = [base]
            fallback = True
            warnings.append("fell back to homepage-only extraction")
        except Exception as exc2:  # noqa: BLE001 - final fallback
            logger.warning("homepage schema extraction failed: %s", exc2)
            warnings.append(f"homepage schema extraction failed: {exc2}")

            graph = SmartScraperGraph(
                prompt=SITE_PROFILE_PROMPT,
                source=base,
                config=graph_config(),
                schema=None,
            )
            result = graph.run()
            pages = [base]
            fallback = True
            warnings.append("fell back to homepage-only JSON extraction")

    profile_dict = _coerce_profile(result)
    profile = _normalize_profile(profile_dict, pages, warnings)

    elapsed_ms = round((time.monotonic() - started) * 1000)
    return {
        "url": base,
        "profile": profile,
        "pages": pages,
        "model": nim_model_name(),
        "prompt_version": PROMPT_VERSION,
        "fallback": fallback,
        "elapsed_ms": elapsed_ms,
    }
