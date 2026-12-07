"""Prompt for generic topic/source research."""

RESEARCH_PROMPT_VERSION = "web_research_v1"

RESEARCH_PROMPT = """
You are building a factual research brief for the topic: {topic}

Use only facts explicitly supported by CONTENT WEBSITE 1..N. Do not invent,
infer, or fill gaps with general knowledge.

RULES:
- Every key fact, timeline event, and statistic must include the source_url
  where it appears.
- Preserve dates, names, numbers, and units exactly as written.
- If a source conflicts with another, put the conflict in uncertainties rather
  than silently choosing one.
- If a field is missing, return an empty list or empty string and add a short
  uncertainty note.
- Do not mention VideoSync, our video service, our plans, pricing, or any
  capability not present in the sources.

Extract:
- topic
- summary
- key_facts
- timeline
- statistics
- sources
- uncertainties
""".strip()
