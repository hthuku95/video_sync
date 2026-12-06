"""Deterministic page discovery for a website.

ScrapeGraphAI is an extraction engine, not a complete sitemap crawler. This
module finds the priority pages first: sitemap.xml (including sitemap indexes),
then same-host navigation links from the homepage. It deliberately avoids
following the first N links in DOM/alphabetical order.
"""

from __future__ import annotations

import ipaddress
import logging
import os
import re
import socket
import warnings
from typing import Iterable
from urllib.parse import urljoin, urlparse, urlunparse

import httpx
from bs4 import BeautifulSoup, XMLParsedAsHTMLWarning

logger = logging.getLogger(__name__)

DEFAULT_MAX_PAGES = 12
MAX_PAGES_LIMIT = 20

PRIORITY_PATHS = (
    "/features",
    "/feature",
    "/pricing",
    "/plans",
    "/product",
    "/products",
    "/solutions",
    "/use-cases",
    "/how-it-works",
    "/platform",
    "/integrations",
    "/about",
    "/company",
    "/customers",
    "/case-studies",
    "/testimonials",
    "/contact",
)

SKIP_PATH_PARTS = (
    "/wp-json",
    "/wp-content",
    "/feed",
    "/rss",
    "/search",
    "/login",
    "/signin",
    "/sign-in",
    "/signup",
    "/sign-up",
    "/register",
    "/account",
    "/cart",
    "/checkout",
    "/privacy",
    "/terms",
    "/legal",
    "/cookie",
    "/cookies",
    "/sitemap",
    "/robots",
    "/imprint",
    "/status",
    "/careers",
    "/jobs",
    "/press",
    "/cdn-cgi",
    "/api/",
    "/graphql",
    "/static/",
    "/assets/",
    "/images/",
    "/img/",
    "/fonts/",
    "/css/",
    "/js/",
)

SKIP_EXTENSIONS = (
    ".pdf",
    ".zip",
    ".gz",
    ".tar",
    ".mp4",
    ".mp3",
    ".wav",
    ".mov",
    ".avi",
    ".mkv",
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".svg",
    ".webp",
    ".ico",
    ".woff",
    ".woff2",
    ".ttf",
    ".eot",
    ".doc",
    ".docx",
    ".xls",
    ".xlsx",
    ".ppt",
    ".pptx",
    ".xml",
    ".json",
)

LOCALE_PREFIXES = (
    "/en",
    "/en-us",
    "/en-gb",
    "/de",
    "/fr",
    "/es",
    "/it",
    "/pt",
    "/nl",
    "/ja",
    "/ko",
    "/zh",
    "/ru",
    "/ar",
    "/hi",
    "/tr",
    "/pl",
    "/sv",
    "/da",
    "/fi",
    "/no",
)

USER_AGENT = (
    "Mozilla/5.0 (compatible; VideoSyncSiteProfile/1.0; "
    "+https://videosync.ink)"
)


def _allow_private() -> bool:
    return os.getenv("SCRAPEGRAPH_ALLOW_PRIVATE", "").strip().lower() in {
        "1",
        "true",
        "yes",
        "on",
    }


def _host_key(host: str | None) -> str:
    return (host or "").lower().removeprefix("www.")


def _ip_is_public(raw_ip: str) -> bool:
    try:
        ip = ipaddress.ip_address(raw_ip.split("%", 1)[0])
    except ValueError:
        return False
    return not (
        ip.is_private
        or ip.is_loopback
        or ip.is_link_local
        or ip.is_multicast
        or ip.is_reserved
        or ip.is_unspecified
    )


def is_safe_url(url: str) -> bool:
    """Reject non-HTTP and private/link-local destinations (SSRF guard)."""
    if _allow_private():
        return True

    parsed = urlparse(url)
    if parsed.scheme not in {"http", "https"} or not parsed.hostname:
        return False

    host = parsed.hostname
    if host.lower() in {"localhost", "localhost.localdomain"} or host.endswith(".local"):
        return False

    try:
        ipaddress.ip_address(host)
        return _ip_is_public(host)
    except ValueError:
        pass

    try:
        infos = socket.getaddrinfo(host, None)
    except socket.gaierror:
        # Let the fetch fail naturally; an unresolvable host is not SSRF.
        return True

    return all(_ip_is_public(info[4][0]) for info in infos)


def normalize_base_url(url: str) -> str:
    raw = (url or "").strip()
    if not raw:
        raise ValueError("url is required")
    if not raw.startswith(("http://", "https://")):
        raw = "https://" + raw

    parsed = urlparse(raw)
    if parsed.scheme not in {"http", "https"} or not parsed.netloc:
        raise ValueError(f"invalid URL: {url}")
    if not is_safe_url(raw):
        raise ValueError("URL resolves to a private or unsupported address")

    path = parsed.path or "/"
    return urlunparse((parsed.scheme, parsed.netloc, path, "", "", ""))


def normalize_page_url(url: str, base_url: str) -> str | None:
    absolute = urljoin(base_url, url.strip())
    parsed = urlparse(absolute)
    base = urlparse(base_url)

    if parsed.scheme not in {"http", "https"}:
        return None
    if _host_key(parsed.hostname) != _host_key(base.hostname):
        return None
    if not is_page_path(parsed.path):
        return None

    path = parsed.path or "/"
    if path != "/":
        path = path.rstrip("/")

    # Canonicalize www/non-www to the host the caller supplied. This prevents
    # the same page being fetched twice (and crowding out priority pages).
    netloc = parsed.netloc
    if _host_key(parsed.hostname) == _host_key(base.hostname):
        netloc = base.netloc

    return urlunparse((parsed.scheme, netloc, path, "", "", ""))


def is_page_path(path: str) -> bool:
    lower = (path or "/").lower()
    if lower in {"", "/"}:
        return True
    if any(
        lower == prefix or lower.startswith(prefix + "/")
        for prefix in LOCALE_PREFIXES
    ):
        return False
    if any(part in lower for part in SKIP_PATH_PARTS):
        return False
    if lower.endswith(SKIP_EXTENSIONS):
        return False
    return True


def priority_score(url: str) -> float:
    """Lower is better. The homepage always wins."""
    path = urlparse(url).path.rstrip("/").lower() or "/"
    if path == "/":
        return -1000

    for index, prefix in enumerate(PRIORITY_PATHS):
        if path == prefix or path.startswith(prefix + "/"):
            return index

    return 100 + path.count("/") + min(len(path), 200) / 1000.0


def _extract_links(html: str, base_url: str) -> list[str]:
    soup = BeautifulSoup(html or "", "html.parser")
    found: list[str] = []
    for tag in soup.find_all("a", href=True):
        href = tag.get("href")
        if not href:
            continue
        normalized = normalize_page_url(str(href), base_url)
        if normalized:
            found.append(normalized)
    return found


def _extract_sitemap_locs(xml_text: str) -> tuple[list[str], list[str]]:
    """Return (page locations, child sitemap locations)."""
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", category=XMLParsedAsHTMLWarning)
        soup = BeautifulSoup(xml_text or "", "html.parser")
    locs = [loc.get_text(strip=True) for loc in soup.find_all("loc")]
    if soup.find("sitemapindex") is not None:
        return [], locs
    return locs, []


def _fetch_text(client: httpx.Client, url: str) -> str | None:
    try:
        response = client.get(url)
        if response.status_code >= 400:
            logger.info("discovery: HTTP %s for %s", response.status_code, url)
            return None
        return response.text[:2_000_000]
    except Exception as exc:  # noqa: BLE001 - discovery must not fail the graph
        logger.info("discovery: fetch failed for %s: %s", url, exc)
        return None


def _fetch_homepage(client: httpx.Client, base_url: str) -> tuple[str, str | None]:
    """Fetch the homepage and resolve redirects before using its host.

    Prospect records often point at a Product Hunt/redirect URL. Discovery must
    run against the final site, not the redirector's host.
    """
    try:
        response = client.get(base_url)
        final_url = str(response.url)
        if final_url and final_url != base_url:
            try:
                base_url = normalize_base_url(final_url)
            except ValueError:
                pass
        text = response.text if response.status_code < 400 else None
        return base_url, (text[:2_000_000] if text else None)
    except Exception as exc:  # noqa: BLE001 - discovery must not fail the graph
        logger.info("discovery: homepage fetch failed for %s: %s", base_url, exc)
        return base_url, None


def _sitemap_candidates(client: httpx.Client, base_url: str) -> list[str]:
    base = urlparse(base_url)
    origin = f"{base.scheme}://{base.netloc}"
    candidates = [
        f"{origin}/sitemap.xml",
        f"{origin}/sitemap_index.xml",
        f"{origin}/sitemap-index.xml",
    ]

    robots = _fetch_text(client, f"{origin}/robots.txt")
    if robots:
        for match in re.finditer(r"(?im)^\s*sitemap:\s*(\S+)", robots):
            candidates.append(urljoin(origin, match.group(1).strip()))

    return list(dict.fromkeys(candidates))


def _collect_sitemap_urls(client: httpx.Client, base_url: str) -> list[str]:
    queue = _sitemap_candidates(client, base_url)
    seen_sitemaps: set[str] = set()
    pages: list[str] = []

    while queue and len(seen_sitemaps) < 5:
        sitemap_url = queue.pop(0)
        if sitemap_url in seen_sitemaps:
            continue
        seen_sitemaps.add(sitemap_url)

        xml_text = _fetch_text(client, sitemap_url)
        if not xml_text:
            continue

        locs, children = _extract_sitemap_locs(xml_text)
        for child in children:
            child_url = urljoin(sitemap_url, child)
            if child_url not in seen_sitemaps:
                queue.append(child_url)

        for loc in locs:
            normalized = normalize_page_url(loc, base_url)
            if normalized:
                pages.append(normalized)

    return pages


def discover_urls(
    base_url: str,
    max_pages: int = DEFAULT_MAX_PAGES,
    timeout: float = 20.0,
    client: httpx.Client | None = None,
) -> list[str]:
    """Discover homepage + priority same-host pages.

    The returned list always starts with the normalized homepage. It is capped
    at ``max_pages`` (hard max 20).
    """
    base = normalize_base_url(base_url)
    limit = max(1, min(int(max_pages), MAX_PAGES_LIMIT))

    owns_client = client is None
    if client is None:
        client = httpx.Client(
            follow_redirects=True,
            timeout=timeout,
            headers={"User-Agent": USER_AGENT, "Accept": "text/html,*/*"},
        )

    try:
        base, homepage = _fetch_homepage(client, base)
        sitemap_pages = _collect_sitemap_urls(client, base)
        nav_pages = _extract_links(homepage or "", base)
    finally:
        if owns_client:
            client.close()

    candidates: list[str] = [base, *sitemap_pages, *nav_pages]
    deduped: list[str] = []
    seen: set[str] = set()
    for candidate in candidates:
        key = candidate.rstrip("/") or "/"
        if key not in seen:
            seen.add(key)
            deduped.append(candidate)

    deduped.sort(key=lambda url: (priority_score(url), len(url), url))
    if base not in deduped:
        deduped.insert(0, base)

    return deduped[:limit]


def candidate_paths(urls: Iterable[str]) -> list[str]:
    """Small helper for logs/tests."""
    return [urlparse(url).path or "/" for url in urls]
