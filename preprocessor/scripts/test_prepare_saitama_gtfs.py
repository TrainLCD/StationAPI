import hashlib
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.error import HTTPError
from zipfile import ZipFile

import prepare_saitama_gtfs as feeds


class SaitamaArchiveTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.archives = root / "archives"
        self.archives.mkdir()
        self.cache = root / "cache"
        self.registration = Path("zz_gtfs_test.json")
        self.url = feeds.PORTAL + "123"
        locations = patch.multiple(feeds, ARCHIVES=self.archives, CACHE=self.cache)
        locations.start()
        self.addCleanup(locations.stop)
        self.write_archive()

    def write_archive(self, start="20000101", end="29991231", omit=None, **overrides):
        buf = io.BytesIO()
        with ZipFile(buf, "w") as archive:
            archive.writestr("feed_info.txt", f"feed_start_date,feed_end_date\n{start},{end}\n")
            for name in sorted(feeds.REQUIRED - {omit}):
                archive.writestr(name, "test")
        data = buf.getvalue()
        manifest = dict(source=self.url, catalog="dataset", updated="revision",
                        sha256=hashlib.sha256(data).hexdigest())
        manifest.update(overrides)
        (self.archives / "123.json").write_text(json.dumps(manifest))
        (self.archives / "123.zip").write_bytes(data)

    def stage(self, catalog):
        forbidden = HTTPError(self.url, 403, "Forbidden", {}, None)
        with patch.object(feeds, "get", side_effect=[forbidden, catalog]):
            feeds.stage(self.registration, self.url, "123")

    def test_502_uses_checked_archive(self):
        self.stage(HTTPError(feeds.CATALOG, 502, "Bad Gateway", {}, None))
        self.assertEqual((self.cache / self.registration.stem / "stops.txt").read_text(), "test")

    def test_502_rejects_invalid_archives(self):
        for change in (dict(start="29990101"), dict(end="20000101"), dict(sha256="wrong"),
                       dict(source="wrong"), dict(omit="stops.txt")):
            with self.subTest(change=change):
                self.write_archive(**change)
                with self.assertRaises(ValueError):
                    self.stage(HTTPError(feeds.CATALOG, 502, "Bad Gateway", {}, None))
                self.assertFalse((self.cache / self.registration.stem).exists())

    def test_404_is_fatal(self):
        with self.assertRaises(HTTPError) as caught:
            self.stage(HTTPError(feeds.CATALOG, 404, "Not Found", {}, None))
        self.assertEqual(caught.exception.code, 404)

    def test_healthy_catalog_still_checks_revision(self):
        dataset = dict(state="active", license_id="pdl", resources=[dict(url=self.url)],
                       extras=[dict(key="updatedat", value="revision")])
        self.stage(json.dumps(dict(success=True, result=dataset)))
        dataset["extras"][0]["value"] = "newer"
        with self.assertRaisesRegex(ValueError, "metadata changed"):
            self.stage(json.dumps(dict(success=True, result=dataset)))
