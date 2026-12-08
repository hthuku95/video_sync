"""Prompt for public contact extraction."""

CONTACT_PROMPT_VERSION = "contact_profile_v1"

CONTACT_PROMPT = """
You are extracting public contact channels for: {url}

Use only contact information explicitly visible in CONTENT WEBSITE 1..N.

RULES:
- Never invent an email address, social handle, or contact URL.
- Only return emails that appear in the page text or a mailto: link.
- Only return social profiles that appear as links on the page.
- Prefer founder/sales/partnership contacts over support/ticket/noreply inboxes.
- Return the contact form URL if the page has a contact form.
- Set source_url to the exact page where the channel appears.
- Do not mention VideoSync or our services.
- If a field is absent, leave it empty and add a warning.

Extract:
- site_name and domain
- public_emails (email, role, context, source_url, method)
- socials (platform, handle, url, source_url)
- contact_form_url
- contact_page_urls
- warnings
""".strip()
