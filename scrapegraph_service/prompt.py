"""Prompt for factual site-profile extraction."""

PROMPT_VERSION = "site_profile_v1"

SITE_PROFILE_PROMPT = """
You are building a factual profile of the business whose pages are provided in
CONTENT WEBSITE 1..N. This profile will be used to write a video FOR that
business.

Use only facts explicitly supported by the supplied page content. Do not infer,
invent, or fill gaps with general knowledge.

CRITICAL RULES:
- The subject is the prospect's product, not VideoSync.
- Never mention VideoSync, our video service, our plans, our pricing, our
  capabilities, or any "starter offer".
- Never describe a video-generation service unless the prospect's own pages
  describe one.
- For every feature, pricing entry, and proof point, set source_url to the page
  where it appears.
- If a field is not supported, return an empty string or an empty list. Add a
  short warning instead of guessing.
- Identify the prospect's own call to action and its target URL.
- Prefer the prospect's own product language over paraphrase.

Extract:
- site_name, tagline, description
- category and audience
- features with descriptions and source URLs
- pricing plans with displayed price, billing period, and source URLs
- the prospect's CTA text and URL
- public social proof
- public contact channels
- any warnings about missing or conflicting facts
""".strip()
