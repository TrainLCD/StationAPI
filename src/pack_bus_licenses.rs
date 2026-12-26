//! 登録データの公開項目だけを、Wasm が直接参照できる静的な表にする。
use serde::Deserialize;
use std::{collections::BTreeMap, fs, io::Write, path::Path};

#[derive(Deserialize)]
struct Feed {
    name: String,
    source: String,
    license: String,
    #[serde(flatten)]
    operator: Operator,
    #[serde(default)]
    agencies: BTreeMap<String, Operator>,
}

#[derive(Deserialize)]
struct Operator {
    company_cd: Option<i32>,
    company: Option<Company>,
}

#[derive(Deserialize)]
struct Company {
    name: String,
    name_full: Option<String>,
}

fn terms(value: &str) -> (&str, Option<&str>) {
    if let Some((label, url)) = value.strip_suffix('）').and_then(|v| v.split_once('（')) {
        if url.starts_with("https://") {
            return (label, Some(url));
        }
    }
    let url = match value {
        "CC BY 4.0" => "https://creativecommons.org/licenses/by/4.0/",
        "CC BY 2.1 JP" => "https://creativecommons.org/licenses/by/2.1/jp/",
        "CC0" | "CC0 1.0" => "https://creativecommons.org/publicdomain/zero/1.0/",
        "公共交通オープンデータ基本ライセンス"
        | "Public Transportation Open Data Basic License" => {
            "https://developer.odpt.org/terms/data_basic_license.html"
        }
        "公共交通データHUBシステム利用規約" => {
            "https://www.ptd-hs.jp/static/PTD-HS-UserPolicy.pdf"
        }
        "公共データ利用規約第1.0版（PDL1.0）" => {
            "https://www.digital.go.jp/resources/open_data/public_data_license_v1.0"
        }
        // 版が不明な CC BY などは、推測でリンクを補わない。
        _ => return (value, None),
    };
    (value, Some(url))
}

fn public_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

pub fn write(out_dir: &Path) {
    println!("cargo:rerun-if-changed=data/gtfs-feeds");
    let mut companies = BTreeMap::new();
    #[derive(Deserialize)]
    struct Row {
        company_cd: i32,
        company_name: String,
        company_name_h: Option<String>,
    }
    for row in csv::Reader::from_path("data/1!companies.csv")
        .unwrap()
        .deserialize()
    {
        let row: Row = row.unwrap();
        companies.insert(
            row.company_cd,
            row.company_name_h.unwrap_or(row.company_name),
        );
    }

    let mut feeds = BTreeMap::new();
    let mut paths: Vec<_> = fs::read_dir("data/gtfs-feeds")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    for path in paths {
        let id = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let feed: Feed = serde_json::from_slice(&fs::read(&path).unwrap())
            .unwrap_or_else(|e| panic!("{id}: {e}"));
        let operators = if feed.agencies.is_empty() {
            vec![feed.operator]
        } else {
            feed.agencies.into_values().collect()
        };
        let mut codes = Vec::new();
        for operator in operators {
            let code = operator
                .company_cd
                .unwrap_or_else(|| panic!("{id}: company_cd が必要です"));
            if let Some(company) = operator.company {
                companies.insert(
                    code,
                    company
                        .name_full
                        .filter(|s| !s.is_empty())
                        .unwrap_or(company.name),
                );
            }
            codes.push(code);
        }
        feeds.insert((feed.name, id), (codes, feed.source, feed.license));
    }
    // 別の登録で定義された事業者も参照できるように、全件を読んでから解決する。
    let mut output = fs::File::create(out_dir.join("bus_data_licenses.rs")).unwrap();
    writeln!(output, "&[").unwrap();
    for ((name, id), (codes, source, value)) in feeds {
        let mut names: Vec<_> = codes
            .iter()
            .map(|code| {
                companies
                    .get(code)
                    .unwrap_or_else(|| panic!("{id}: 未定義の事業者 {code}"))
            })
            .collect();
        names.sort();
        names.dedup();
        let (license, license_url) = terms(&value);
        assert!(
            !name.trim().is_empty()
                && !license.trim().is_empty()
                && public_url(&source)
                && license_url.is_none_or(public_url),
            "{id}: 出典または規約が不正です"
        );
        writeln!(output, "BusDataLicense {{ id: {id:?}, name: {name:?}, operator_names: &{names:?}, source_url: {source:?}, license: {license:?}, license_url: {license_url:?} }},").unwrap();
    }
    writeln!(output, "]").unwrap();
}
