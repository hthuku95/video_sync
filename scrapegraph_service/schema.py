"""Output schema for a prospect site profile.

Keep this schema small and factual. The video script is generated from this
profile, so every field must be supportable by the crawled pages.
"""

from __future__ import annotations

from pydantic import BaseModel, Field


class Feature(BaseModel):
    name: str = Field(default="", description="Short feature or capability name.")
    description: str = Field(
        default="",
        description="One factual sentence explaining the feature, using the site's own wording where possible.",
    )
    source_url: str = Field(
        default="",
        description="The exact page URL where this feature is stated.",
    )


class PricingPlan(BaseModel):
    name: str = Field(default="", description="Plan or package name.")
    price: str = Field(default="", description="Displayed price, including currency.")
    billing_period: str = Field(
        default="",
        description="Billing period, e.g. month, year, one-time.",
    )
    source_url: str = Field(
        default="",
        description="The exact page URL where this pricing is stated.",
    )


class CallToAction(BaseModel):
    text: str = Field(default="", description="The prospect's own CTA text.")
    url: str = Field(default="", description="The prospect's CTA target URL.")


class Claim(BaseModel):
    claim: str = Field(default="", description="A factual proof point or claim.")
    source_url: str = Field(
        default="",
        description="The exact page URL where this claim is stated.",
    )


class SiteProfile(BaseModel):
    site_name: str = Field(default="", description="The prospect's product or business name.")
    tagline: str = Field(default="", description="The prospect's own headline or tagline.")
    description: str = Field(
        default="",
        description="What the prospect offers, in two or three factual sentences.",
    )
    category: str = Field(default="", description="Product category, e.g. email infrastructure.")
    audience: str = Field(default="", description="Who the product is for.")
    features: list[Feature] = Field(default_factory=list)
    pricing: list[PricingPlan] = Field(default_factory=list)
    cta: CallToAction = Field(default_factory=CallToAction)
    social_proof: list[Claim] = Field(default_factory=list)
    contact: dict[str, str] = Field(
        default_factory=dict,
        description="Public contact channels, e.g. email, phone, support URL.",
    )
    source_urls: list[str] = Field(
        default_factory=list,
        description="Page URLs that were read for this profile.",
    )
    warnings: list[str] = Field(
        default_factory=list,
        description="Facts that were missing, ambiguous, or could not be verified.",
    )
