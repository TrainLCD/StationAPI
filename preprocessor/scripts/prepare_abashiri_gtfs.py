"""Use the official Abashiri archive covering the build date, when available."""
import csv
import shutil
from datetime import datetime
from io import TextIOWrapper
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZipFile
from zoneinfo import ZoneInfo


def prepare(data, service_date):
    cache = data / "gtfs-cache" / "zz_gtfs_0437_hokkaido_0028"
    if cache.exists():
        with (cache / "feed_info.txt").open(encoding="utf-8-sig", newline="") as raw:
            cached, = csv.DictReader(raw)
        if cached["feed_start_date"] <= service_date <= cached["feed_end_date"]:
            return
        shutil.rmtree(cache)
    for path in sorted((data / "gtfs-archives" / "abashiri").glob("*.zip"), reverse=True):
        with ZipFile(path) as archive:
            with archive.open("feed_info.txt") as raw:
                info, = csv.DictReader(TextIOWrapper(raw, encoding="utf-8-sig"))
            if not info["feed_start_date"] <= service_date <= info["feed_end_date"]:
                continue
            cache.parent.mkdir(parents=True, exist_ok=True)
            with TemporaryDirectory(dir=cache.parent) as tmp:
                staging = Path(tmp) / "feed"
                staging.mkdir()
                for entry in archive.infolist():
                    if entry.is_dir() or not entry.filename.endswith(".txt"):
                        continue
                    dest = staging / Path(entry.filename).name
                    with archive.open(entry) as src, dest.open("xb") as dst:
                        shutil.copyfileobj(src, dst)
                staging.rename(cache)
            print(f"網走バス: {path.name}")
            return


if __name__ == "__main__":
    prepare(Path("data"), datetime.now(ZoneInfo("Asia/Tokyo")).strftime("%Y%m%d"))
