"""Build the public attribution page from active GTFS registrations, offline."""
import csv
from html import escape
import json
from pathlib import Path
from string import Template
from urllib.parse import urlsplit


ODPT = "https://developer.odpt.org/terms/data_basic_license.html"
TERMS = {
    "CC BY 4.0": "https://creativecommons.org/licenses/by/4.0/",
    "CC BY 2.1 JP": "https://creativecommons.org/licenses/by/2.1/jp/",
    "CC0": "https://creativecommons.org/publicdomain/zero/1.0/",
    "CC0 1.0": "https://creativecommons.org/publicdomain/zero/1.0/",
    "公共交通オープンデータ基本ライセンス": ODPT,
    "Public Transportation Open Data Basic License": ODPT,
    "公共交通データHUBシステム利用規約": "https://www.ptd-hs.jp/static/PTD-HS-UserPolicy.pdf",
    "公共データ利用規約第1.0版（PDL1.0）": "https://www.digital.go.jp/resources/open_data/public_data_license_v1.0",
}


def link(url, label):
    parsed = urlsplit(url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname or parsed.username is not None:
        raise ValueError(f"Invalid public attribution URL for {label}")
    return f'<a href="{escape(url)}">{escape(label)}</a>'


def license_label(license):
    # Some local terms include the publisher's own URL in the license field.
    label, sep, suffix = license.partition("（https://")
    if sep and suffix.endswith("）"):
        return link("https://" + suffix[:-1], label)
    # Do not infer a license version from an ambiguous label such as "CC BY".
    if license in TERMS:
        return link(TERMS[license], license)
    return escape(license)


def render_licenses(data: Path) -> str:
    with (data / "1!companies.csv").open(encoding="utf-8-sig", newline="") as file:
        companies = {
            int(row["company_cd"]): row["company_name_h"] or row["company_name"]
            for row in csv.DictReader(file)
        }

    entries = []
    for path in sorted((data / "gtfs-feeds").glob("*.json")):
        feed = json.loads(path.read_text(encoding="utf-8"))
        if not all(feed[key].strip() for key in ("name", "source", "license")):
            raise ValueError(f"Missing attribution in {path}")
        agencies = feed["agencies"].values() if "agencies" in feed else [feed]
        codes = []
        for agency in agencies:
            code = agency["company_cd"]
            codes.append(code)
            if "company" in agency:
                company = agency["company"]
                companies[code] = company.get("name_full") or company["name"]
        entries.append((feed, codes))

    if not entries:
        raise ValueError("No GTFS registrations found")
    rows = []
    for feed, codes in sorted(entries, key=lambda entry: entry[0]["name"]):
        operators = "、".join(sorted({companies[code] for code in codes}))
        rows.append(
            f'<li><div>{link(feed["source"], feed["name"])}'
            f'<p>{escape(operators)}</p></div>'
            f'<span>{license_label(feed["license"])}</span></li>'
        )
    template = Template(Path(__file__).with_name("bus_licenses.html").read_text(encoding="utf-8"))
    return template.substitute(count=len(rows), rows="\n".join(rows))
