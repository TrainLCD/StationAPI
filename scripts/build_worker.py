"""Package the bus pages from the same Cargo build as the Worker."""
import json
from pathlib import Path
import shutil
import subprocess
import sys

from bus_licenses import render_licenses


def main():
    package = subprocess.check_output(
        ["cargo", "pkgid", "-p", "stationapi-worker"], text=True
    ).strip()
    out_dir = None
    args = ["worker-build", "--release", "--", "--message-format=json-render-diagnostics"]
    with subprocess.Popen(args, stdout=subprocess.PIPE, text=True) as build:
        for line in build.stdout:
            if not line.startswith("{"):
                print(line, end="", flush=True)
                continue
            message = json.loads(line)
            if message.get("reason") == "build-script-executed" and message["package_id"] == package:
                out_dir = Path(message["out_dir"])
        if build.wait():
            sys.exit(build.returncode)

    if out_dir is None:
        sys.exit("Cargo did not report the StationAPI build output")
    dest = Path("build/bus-assets")
    dest.mkdir(exist_ok=True)
    (dest / "bus-licenses.html").write_text(render_licenses(Path("data")), encoding="utf-8")
    count = int((out_dir / "bus-page-count").read_text())
    for page in range(count):
        name = f"{page}.bin"
        shutil.copyfile(out_dir / "bus-assets" / name, dest / name)
    # worker-build can retain an existing output directory on cached builds.
    for old in dest.glob("*.bin"):
        if int(old.stem) >= count:
            old.unlink()
    print(f"Packaged {count} bus service pages")


if __name__ == "__main__":
    main()
