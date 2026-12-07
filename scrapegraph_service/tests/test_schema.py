from schema import SiteProfile
from schema_research import ResearchProfile


def test_research_profile_defaults_are_empty_not_invented():
    profile = ResearchProfile()
    assert profile.topic == ""
    assert profile.key_facts == []
    assert profile.timeline == []
    assert profile.statistics == []
    assert profile.uncertainties == []


def test_site_profile_defaults_are_empty_not_invented():
    profile = SiteProfile()
    assert profile.site_name == ""
    assert profile.features == []
    assert profile.pricing == []
    assert profile.cta.text == ""
    assert profile.warnings == []
