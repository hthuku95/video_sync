"""Public contact enrichment schema."""

from __future__ import annotations

from pydantic import BaseModel, Field


class PublicEmail(BaseModel):
    email: str = Field(default="", description="A publicly published email address.")
    role: str = Field(default="", description="Role/context, e.g. founder, sales, support.")
    context: str = Field(default="", description="Surrounding label or sentence.")
    source_url: str = Field(default="", description="Page where the email appears.")
    method: str = Field(
        default="text",
        description="mailto, text, or obfuscated.",
    )


class SocialProfile(BaseModel):
    platform: str = Field(default="", description="instagram, x, linkedin, youtube, tiktok, facebook, github.")
    handle: str = Field(default="", description="Normalized handle without @ where applicable.")
    url: str = Field(default="", description="Absolute public profile URL.")
    source_url: str = Field(default="", description="Page where the link appears.")


class ContactProfile(BaseModel):
    site_name: str = Field(default="")
    domain: str = Field(default="")
    public_emails: list[PublicEmail] = Field(default_factory=list)
    socials: list[SocialProfile] = Field(default_factory=list)
    contact_form_url: str = Field(default="")
    contact_page_urls: list[str] = Field(default_factory=list)
    warnings: list[str] = Field(default_factory=list)
