from contact_extract import extract_from_html
from schema_contact import ContactProfile


def test_contact_profile_defaults():
    profile = ContactProfile()
    assert profile.public_emails == []
    assert profile.socials == []
    assert profile.contact_form_url == ""


def test_extracts_emails_socials_and_form():
    html = """
    <html><body>
      <a href="mailto:founder@acme.example">Email founder</a>
      <p>Sales: sales@acme.example</p>
      <a href="https://instagram.com/acmehq">Instagram</a>
      <a href="https://x.com/acmehq">X</a>
      <a href="https://twitter.com/someone/status/123">Tweet</a>
      <a href="https://www.linkedin.com/company/acme">LinkedIn</a>
      <form action="/contact"></form>
    </body></html>
    """
    found = extract_from_html(html, "https://acme.example/")
    assert "founder@acme.example" in {e["email"] for e in found["emails"]}
    assert "sales@acme.example" in {e["email"] for e in found["emails"]}
    social_keys = {(s["platform"], s["handle"]) for s in found["socials"]}
    assert ("instagram", "acmehq") in social_keys
    assert ("x", "acmehq") in social_keys
    assert ("x", "someone") not in social_keys
    assert ("linkedin", "acme") in social_keys
    assert "https://acme.example/contact" in found["contact_forms"]


def test_ignores_assets_and_invalid_emails():
    html = """
    <html><body>
      <img src="logo@2x.png">
      <p>Not an email: hello@example.png</p>
      <a href="mailto:hello@acme.example">Hello</a>
    </body></html>
    """
    found = extract_from_html(html, "https://acme.example/")
    assert {e["email"] for e in found["emails"]} == {"hello@acme.example"}
