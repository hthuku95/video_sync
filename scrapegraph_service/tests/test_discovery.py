import httpx

import discovery


def test_priority_homepage_first():
    assert discovery.priority_score("https://example.com/") < discovery.priority_score(
        "https://example.com/pricing"
    )
    assert discovery.priority_score(
        "https://example.com/pricing"
    ) < discovery.priority_score("https://example.com/blog/post")


def test_skips_assets_locales_and_account_pages():
    assert discovery.is_page_path("/features") is True
    assert discovery.is_page_path("/pricing") is True
    assert discovery.is_page_path("/blog/post") is True
    assert discovery.is_page_path("/fr/pricing") is False
    assert discovery.is_page_path("/en/docs") is False
    assert discovery.is_page_path("/design") is True
    assert discovery.is_page_path("/images/hero.png") is False
    assert discovery.is_page_path("/login") is False
    assert discovery.is_page_path("/privacy") is False


def test_rejects_private_urls():
    assert discovery.is_safe_url("http://127.0.0.1") is False
    assert discovery.is_safe_url("http://localhost") is False
    assert discovery.is_safe_url("http://169.254.169.254") is False


def test_normalizes_same_host_only():
    base = "https://example.com/"
    assert (
        discovery.normalize_page_url("https://example.com/pricing/", base)
        == "https://example.com/pricing"
    )
    assert (
        discovery.normalize_page_url("https://www.example.com/about", base)
        == "https://example.com/about"
    )
    assert discovery.normalize_page_url("https://other.example/pricing", base) is None


def test_discover_resolves_redirect_before_host_filter(monkeypatch):
    monkeypatch.setattr(discovery, "is_safe_url", lambda _url: True)

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.host == "redirect.example":
            return httpx.Response(
                302, headers={"Location": "https://example.com/"}
            )
        if request.url.path == "/":
            return httpx.Response(
                200, text='<a href="/pricing">Pricing</a><a href="/features">Features</a>'
            )
        return httpx.Response(404)

    client = httpx.Client(
        transport=httpx.MockTransport(handler), follow_redirects=True
    )
    try:
        urls = discovery.discover_urls(
            "https://redirect.example", max_pages=3, client=client
        )
    finally:
        client.close()

    assert urls[0] == "https://example.com/"
    assert "https://example.com/pricing" in urls
    assert "https://example.com/features" in urls


def test_discover_uses_sitemap_and_navigation(monkeypatch):
    monkeypatch.setattr(discovery, "is_safe_url", lambda _url: True)

    sitemap = """<?xml version="1.0" encoding="UTF-8"?>
    <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
      <url><loc>https://example.com/features</loc></url>
      <url><loc>https://example.com/pricing</loc></url>
      <url><loc>https://example.com/about</loc></url>
      <url><loc>https://example.com/fr/pricing</loc></url>
      <url><loc>https://example.com/images/hero.png</loc></url>
    </urlset>"""

    homepage = """<html><body>
      <a href="/features">Features</a>
      <a href="/pricing">Pricing</a>
      <a href="/contact">Contact</a>
      <a href="mailto:sales@example.com">Email</a>
    </body></html>"""

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/sitemap.xml":
            return httpx.Response(200, text=sitemap)
        if request.url.path == "/":
            return httpx.Response(200, text=homepage)
        return httpx.Response(404)

    client = httpx.Client(transport=httpx.MockTransport(handler))
    try:
        urls = discovery.discover_urls(
            "https://example.com", max_pages=4, client=client
        )
    finally:
        client.close()

    assert urls[0] == "https://example.com/"
    assert "https://example.com/features" in urls
    assert "https://example.com/pricing" in urls
    assert all("fr/pricing" not in url for url in urls)
    assert all("/images/" not in url for url in urls)
    assert len(urls) <= 4
