import json
from pathlib import Path
import tempfile
import unittest

from bus_licenses import render_licenses


class BusLicensesTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.data = Path(directory.name)
        (self.data / "gtfs-feeds").mkdir()
        (self.data / "1!companies.csv").write_text(
            "company_cd,company_name,company_name_h\n1,既存,既存交通株式会社\n",
            encoding="utf-8",
        )

    def register(self, key, **fields):
        feed = {
            "name": key,
            "source": "https://example.org/source?a=1&b=2",
            "url": "https://example.org/private.zip",
            "license": "CC BY 4.0",
            "company_cd": 1,
            **fields,
        }
        path = self.data / "gtfs-feeds" / f"zz_gtfs_{key}.json"
        path.write_text(json.dumps(feed), encoding="utf-8")
        return path

    def test_only_registered_feeds_and_public_links(self):
        entry = self.register("one", name='A & B <script>"')
        self.register("two", license="CC BY")
        page = render_licenses(self.data)
        self.assertEqual(page.count("<li>"), 2)
        self.assertIn("既存交通株式会社", page)
        self.assertIn("A &amp; B &lt;script&gt;&quot;", page)
        self.assertIn("https://example.org/source?a=1&amp;b=2", page)
        self.assertNotIn("private.zip", page)
        self.assertIn('href="https://creativecommons.org/licenses/by/4.0/"', page)
        self.assertIn("<span>CC BY</span>", page)
        entry.rename(self.data / entry.name)
        self.assertEqual(render_licenses(self.data).count("<li>"), 1)

    def test_all_agencies_and_shared_company_codes(self):
        self.register("first", company_cd=2)
        self.register("second", agencies={
            "a": {"company_cd": 2, "company": {"name": "A", "name_full": "A交通"}},
            "b": {"company_cd": 3, "company": {"name": "B交通"}},
        }, license="利用条件（https://example.org/terms）")
        page = render_licenses(self.data)
        self.assertIn("<p>A交通、B交通</p>", page)
        self.assertIn("<p>A交通</p>", page)
        self.assertIn('<a href="https://example.org/terms">利用条件</a>', page)

    def test_incomplete_or_unsafe_attribution_fails_build(self):
        with self.assertRaises(ValueError):
            render_licenses(self.data)
        for fields in ({"source": "javascript:alert(1)"}, {"license": " "}):
            self.register("bad", **fields)
            with self.assertRaises(ValueError):
                render_licenses(self.data)


if __name__ == "__main__":
    unittest.main()
