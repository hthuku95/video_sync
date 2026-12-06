"""NIM and ScrapeGraphAI configuration.

We deliberately use a ChatOpenAI model instance pointed at NIM's
OpenAI-compatible endpoint. ScrapeGraphAI's MergeAnswersNode only applies
`with_structured_output` for ChatOpenAI/ChatMistralAI models, and its built-in
token map defaults unknown models to 8192 tokens.
"""

from __future__ import annotations

import os

from langchain_openai import ChatOpenAI

DEFAULT_NIM_BASE_URL = "https://integrate.api.nvidia.com/v1"
# 1M-context model: the merged multi-page profile needs the headroom.
DEFAULT_MODEL = "nvidia/nemotron-3-ultra-550b-a55b"
DEFAULT_MODEL_TOKENS = 1_000_000


def _bool_env(name: str, default: bool = False) -> bool:
    raw = os.getenv(name)
    if raw is None:
        return default
    return raw.strip().lower() in {"1", "true", "yes", "on"}


def nim_model_name() -> str:
    return os.getenv("NVIDIA_NIM_MODEL", DEFAULT_MODEL).strip()


def nim_model_tokens() -> int:
    raw = os.getenv("NVIDIA_NIM_MODEL_TOKENS", str(DEFAULT_MODEL_TOKENS))
    try:
        return max(4096, int(raw))
    except ValueError:
        return DEFAULT_MODEL_TOKENS


def nim_llm() -> ChatOpenAI:
    api_key = os.getenv("NVIDIA_API_KEY")
    if not api_key:
        raise RuntimeError("NVIDIA_API_KEY is not set")

    return ChatOpenAI(
        model=nim_model_name(),
        base_url=os.getenv("NIM_BASE_URL", DEFAULT_NIM_BASE_URL),
        api_key=api_key,
        temperature=float(os.getenv("NVIDIA_NIM_TEMPERATURE", "0")),
        max_retries=int(os.getenv("NVIDIA_NIM_MAX_RETRIES", "2")),
        timeout=float(os.getenv("NVIDIA_NIM_TIMEOUT_SECS", "120")),
    )


def graph_config() -> dict:
    """ScrapeGraphAI config for local Playwright/Chromium."""
    return {
        "llm": {
            "model_instance": nim_llm(),
            "model_tokens": nim_model_tokens(),
        },
        "verbose": _bool_env("SCRAPEGRAPH_VERBOSE", False),
        "headless": True,
        "cut": True,
        "loader_kwargs": {
            "timeout": int(os.getenv("PLAYWRIGHT_TIMEOUT_SECS", "60")),
            "retry_limit": int(os.getenv("PLAYWRIGHT_RETRY_LIMIT", "2")),
            "args": [
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--disable-gpu",
            ],
        },
    }
