import csv
import tempfile
import unittest
from pathlib import Path

from prepare_abashiri_gtfs import prepare


class AbashiriArchiveTest(unittest.TestCase):
    def test_existing_cache_across_timetable_change(self):
        archives = Path(__file__).resolve().parents[2] / "data" / "gtfs-archives"
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp)
            (data / "gtfs-archives").symlink_to(archives, target_is_directory=True)
            cache = data / "gtfs-cache" / "zz_gtfs_0437_hokkaido_0028"
            for day, expected in [
                ("20261130", "20261025"),
                ("20261201", "20261201"),
                ("20261202", "20261201"),
            ]:
                with self.subTest(day=day):
                    prepare(data, day)
                    with (cache / "feed_info.txt").open(encoding="utf-8-sig") as raw:
                        self.assertEqual(next(csv.DictReader(raw))["feed_version"], expected)
            prepare(data, "20270105")
            self.assertFalse(cache.exists())


if __name__ == "__main__":
    unittest.main()
