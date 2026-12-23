"""WebDAV, S3 and sitemap bodies are XML written by the server: no entity in one may expand.

The parser behaves today. This pins it, because the behaviour belongs to lxml and
BeautifulSoup and not to this project.
"""

import pytest

pytest.importorskip("lxml")
from bs4 import BeautifulSoup  # noqa: E402

from crawler.listing import page  # noqa: E402


def text_of(xml):
    return BeautifulSoup(xml, page.XML_PARSER).get_text()


def test_an_external_entity_is_not_read(tmp_path):
    secret = tmp_path / "secret"
    secret.write_text("MARKER-8f3a")
    for system in (f"file://{secret}", str(secret)):
        body = (f'<?xml version="1.0"?><!DOCTYPE r [<!ENTITY e SYSTEM "{system}">]>'
                f'<D:multistatus xmlns:D="DAV:"><D:href>/&e;</D:href></D:multistatus>')
        assert "MARKER-8f3a" not in text_of(body)


def test_internal_entities_do_not_multiply():
    levels = ['<!ENTITY a0 "lol">'] + [
        f'<!ENTITY a{i} "{f"&a{i - 1};" * 10}">' for i in range(1, 6)]
    body = f'<?xml version="1.0"?><!DOCTYPE r [{"".join(levels)}]><r>&a5;</r>'
    assert len(text_of(body)) < len(body)
