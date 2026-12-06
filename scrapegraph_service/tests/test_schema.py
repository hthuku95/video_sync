from schema import SiteProfile


def test_site_profile_defaults_are_empty_not_invented():
    profile = SiteProfile()
    assert profile.site_name == ""
    assert profile.features == []
    assert profile.pricing == []
    assert profile.cta.text == ""
    assert profile.warnings == []
