"""Deterministic public-contact extraction, validated against ScrapeGraphAI.

The deterministic pass is the source of truth: an LLM may add role/context, but
it cannot invent an email or social profile. This keeps enrichment honest even
when a page is thin or the model hallucinates.
"""

from __future__ import annotations

import logging
import re
import time
from typing import Iterable
from urllib.parse import urljoin, urlparse, urlunparse

import httpx
from bs4 import BeautifulSoup

from discovery import is_safe_url, normalize_base_url

logger = logging.getLogger(__name__)

CONTACT_PATHS = (
    "",
    "/contact",
    "/contact-us",
    "/contact_us",
    "/about",
    "/about-us",
    "/team",
    "/support",
    "/partners",
    "/company/contact",
    "/imprint",
)

EMAIL_RE = re.compile(
    r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,}\b"
)
SOCIAL_PATTERNS = {
    "instagram": re.compile(r"(?i)instagram\.com/([a-z0-9._]+)"),
    "x": re.compile(r"(?i)(?:x|twitter)\.com/([a-z0-9_]+)"),
    "linkedin": re.compile(r"(?i)linkedin\.com/(?:in|company)/([^/?#]+)"),
    "youtube": re.compile(r"(?i)youtube\.com/(@[^/?#]+|channel/[^/?#]+|c/[^/?#]+)"),
    "tiktok": re.compile(r"(?i)tiktok\.com/@([^/?#]+)"),
    "facebook": re.compile(r"(?i)facebook\.com/([^/?#]+)"),
    "github": re.compile(r"(?i)github\.com/([^/?#]+)"),
}
SOCIAL_SKIP = {
    "instagram": {"p", "reel", "reels", "explore", "accounts", "stories", "tv"},
    "x": {"intent", "share", "home", "i"},
    "linkedin": {"share", "sharing"},
    "tiktok": {"video", "tag"},
    "facebook": {"sharer", "share", "login"},
    "github": {"features", "pricing", "login", "about", "site"},
}


def _origin(url: str) -> str:
    parsed = urlparse(url)
    return f"{parsed.scheme}://{parsed.netloc}"


def _same_host(url: str, base: str) -> bool:
    left = urlparse(url).hostname or ""
    right = urlparse(base).hostname or ""
    return left.removeprefix("www.").lower() == right.removeprefix("www.").lower()


def _clean_url(url: str, base: str) -> str | None:
    absolute = urljoin(base, url.strip())
    parsed = urlparse(absolute)
    if parsed.scheme not in {"http", "https"}:
        return None
    if not _same_host(absolute, base):
        return None
    path = parsed.path or "/"
    if path != "/":
        path = path.rstrip("/")
    return urlunparse((parsed.scheme, parsed.netloc, path, "", "", ""))


def _normalize_email(raw: str) -> str:
    text = raw.strip().strip(".,;:()[]{}<>\"'").lower()
    text = (
        text.replace(" [at] ", "@")
        .replace("[at]", "@")
        .replace("(at)", "@")
        .replace(" [dot] ", ".")
        .replace("[dot]", ".")
        .replace("(dot)", ".")
        .replace("&#64;", "@")
        .replace("&#46;", ".")
    )
    if not text or len(text) > 254 or ".." in text:
        return ""
    if not EMAIL_RE.fullmatch(text):
        return ""
    local, domain = text.rsplit("@", 1)
    if not local or not domain or domain.endswith((".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg")):
        return ""
    return text


def discover_contact_pages(base_url: str, max_pages: int = 8) -> list[str]:
    """Find homepage + known contact/about/team paths without a sitemap.

    Resolve redirects first: Product Hunt and similar links often point at the
    real company site, and contact paths must be built on the final host.
    """
    base = normalize_base_url(base_url)
    limit = max(1, min(int(max_pages), 12))
    candidates: list[str] = []
    seen: set[str] = set()
    homepage_html: str | None = None

    try:
        with httpx.Client(
            follow_redirects=True,
            timeout=20,
            headers={
                "User-Agent": "Mozilla/5.0 (compatible; VideoSyncContactEnrichment/1.0)",
                "Accept": "text/html,*/*",
            },
        ) as client:
            response = client.get(base)
            if response.status_code < 400:
                if str(response.url) != base:
                    try:
                        base = normalize_base_url(str(response.url))
                    except ValueError:
                        pass
                homepage_html = response.text[:2_000_000]
    except Exception as exc:  # noqa: BLE001
        logger.info("contact discovery: homepage crawl failed: %s", exc)

    origin = _origin(base)

    def add(value: str) -> None:
        clean = _clean_url(value, base)
        if clean and clean not in seen:
            seen.add(clean)
            candidates.append(clean)

    add(base)
    for path in CONTACT_PATHS[1:]:
        add(f"{origin}{path}")

    if homepage_html:
        soup = BeautifulSoup(homepage_html, "html.parser")
        for anchor in soup.find_all("a", href=True):
            href = str(anchor.get("href") or "")
            lower = href.lower()
            if any(
                word in lower
                for word in ("contact", "about", "team", "support", "partner", "imprint")
            ):
                add(urljoin(origin, href) if href.startswith("/") else href)

    return candidates[:limit]


def extract_from_html(html: str, source_url: str) -> dict:
    soup = BeautifulSoup(html or "", "html.parser")
    text = soup.get_text(" ", strip=True)
    emails: list[dict] = []
    seen_emails: set[str] = set()

    def add_email(raw: str, method: str) -> None:
        email = _normalize_email(raw)
        if not email or email in seen_emails:
            return
        seen_emails.add(email)
        # Keep a little local context for the LLM/sender; never use it as a
        # substitute for the actual page source.
        context = ""
        idx = text.lower().find(email)
        if idx >= 0:
            context = text[max(0, idx - 80) : idx + len(email) + 80].strip()
        emails.append(
            {
                "email": email,
                "role": "",
                "context": context[:300],
                "source_url": source_url,
                "method": method,
            }
        )

    for anchor in soup.find_all("a", href=True):
        href = str(anchor.get("href") or "")
        if href.lower().startswith("mailto:"):
            add_email(href.split(":", 1)[1].split("?", 1)[0], "mailto")
    for match in EMAIL_RE.finditer(text):
        add_email(match.group(0), "text")

    socials: list[dict] = []
    seen_socials: set[str] = set()
    for anchor in soup.find_all("a", href=True):
        href = str(anchor.get("href") or "")
        absolute = _clean_url(href, source_url) or urljoin(source_url, href)
        parsed = urlparse(absolute)
        segments = [segment for segment in parsed.path.split("/") if segment]
        for platform, pattern in SOCIAL_PATTERNS.items():
            match = pattern.search(absolute)
            if not match:
                continue
            handle = match.group(1).strip("/")
            normalized = handle.lower()
            if normalized in SOCIAL_SKIP.get(platform, set()):
                continue
            # Profile URLs only. A tweet/post URL is not the company's profile.
            if platform in {"x", "twitter"} and len(segments) != 1:
                continue
            if platform == "instagram" and len(segments) != 1:
                continue
            if platform == "tiktok" and (
                len(segments) != 1 or not segments[0].startswith("@")
            ):
                continue
            if platform == "linkedin" and (
                len(segments) != 2 or segments[0] not in {"in", "company"}
            ):
                continue
            if platform == "facebook" and len(segments) != 1:
                continue
            key = f"{platform}:{normalized}"
            if key in seen_socials:
                continue
            seen_socials.add(key)
            socials.append(
                {
                    "platform": platform,
                    "handle": handle,
                    "url": absolute.split("#", 1)[0],
                    "source_url": source_url,
                }
            )

    contact_forms: list[str] = []
    for form in soup.find_all("form"):
        action = str(form.get("action") or "").strip()
        if not action or action.startswith(("javascript:", "#", "mailto:")):
            continue
        absolute = _clean_url(action, source_url)
        if absolute and absolute not in contact_forms:
            contact_forms.append(absolute)

    return {"emails": emails, "socials": socials, "contact_forms": contact_forms}


def extract_candidates(pages: Iterable[str]) -> dict:
    emails: list[dict] = []
    socials: list[dict] = []
    forms: list[str] = []
    seen_emails: set[str] = set()
    seen_socials: set[str] = set()

    with httpx.Client(
        follow_redirects=True,
        timeout=20,
        headers={
            "User-Agent": "Mozilla/5.0 (compatible; VideoSyncContactEnrichment/1.0)",
            "Accept": "text/html,*/*",
        },
    ) as client:
        for page in pages:
            if not is_safe_url(page):
                continue
            try:
                response = client.get(page)
                if response.status_code >= 400:
                    continue
                found = extract_from_html(
                    response.text[:2_000_000],
                    str(response.url),
                )
            except Exception as exc:  # noqa: BLE001
                logger.info("contact page fetch failed for %s: %s", page, exc)
                continue

            for email in found["emails"]:
                if email["email"] not in seen_emails:
                    seen_emails.add(email["email"])
                    emails.append(email)
            for social in found["socials"]:
                key = f"{social['platform']}:{social['handle'].lower()}"
                if key not in seen_socials:
                    seen_socials.add(key)
                    socials.append(social)
            for form in found["contact_forms"]:
                if form not in forms:
                    forms.append(form)

    return {"emails": emails, "socials": socials, "contact_forms": forms}
