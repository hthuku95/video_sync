"""Generic research output for topic/source research."""

from __future__ import annotations

from pydantic import BaseModel, Field


class ResearchFact(BaseModel):
    statement: str = Field(default="", description="A factual statement.")
    source_url: str = Field(default="", description="Page where the fact is stated.")


class ResearchEvent(BaseModel):
    date: str = Field(default="", description="Date or period.")
    event: str = Field(default="", description="What happened.")
    source_url: str = Field(default="", description="Page where the event is stated.")


class ResearchStatistic(BaseModel):
    label: str = Field(default="", description="What the number measures.")
    value: str = Field(default="", description="The number, with units.")
    source_url: str = Field(default="", description="Page where the statistic is stated.")


class ResearchProfile(BaseModel):
    topic: str = Field(default="", description="The research topic.")
    summary: str = Field(
        default="",
        description="A concise factual summary supported by the sources.",
    )
    key_facts: list[ResearchFact] = Field(default_factory=list)
    timeline: list[ResearchEvent] = Field(default_factory=list)
    statistics: list[ResearchStatistic] = Field(default_factory=list)
    sources: list[str] = Field(default_factory=list)
    uncertainties: list[str] = Field(
        default_factory=list,
        description="Important gaps, conflicts, or claims that could not be verified.",
    )
