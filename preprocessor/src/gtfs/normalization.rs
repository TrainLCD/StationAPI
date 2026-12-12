//! 配布元が修正するまで、確認済みのフィード固有の形式不備だけを補正する。
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{fs, path::Path};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Normalization {
    #[serde(rename = "daito_2026")]
    Daito2026,
    AsakaNestedZip,
    SabaeShiftJis,
}

impl Normalization {
    pub(super) fn prepare(self, directory: &Path) -> Result<()> {
        match self {
            Self::SabaeShiftJis => normalize_sabae(directory),
            Self::AsakaNestedZip => unpack_asaka(directory),
            Self::Daito2026 => normalize_daito(directory),
        }
    }
}

fn normalize_sabae(directory: &Path) -> Result<()> {
    for table in ["stops.txt", "translations.txt"] {
        let path = directory.join(table);
        if !path.exists() {
            continue;
        }
        let bytes = fs::read(&path)?;
        let text = encoding_rs::SHIFT_JIS;
        let decoded = match std::str::from_utf8(&bytes) {
            Ok(value) => std::borrow::Cow::Borrowed(value),
            Err(_) => text
                .decode_without_bom_handling_and_without_replacement(&bytes)
                .with_context(|| format!("鯖江市 {table} の文字コードを変換できない"))?,
        };
        if decoded
            .lines()
            .next()
            .is_some_and(|header| header.contains('\t'))
        {
            let mut input = csv::ReaderBuilder::new()
                .delimiter(b'\t')
                .from_reader(decoded.as_bytes());
            let mut output = csv::Writer::from_writer(Vec::new());
            output.write_record(input.headers()?.iter().map(str::trim))?;
            for row in input.records() {
                output.write_record(&row?)?;
            }
            fs::write(path, output.into_inner()?)?;
        } else if std::str::from_utf8(&bytes).is_err() {
            fs::write(path, decoded.as_bytes())?;
        }
    }
    Ok(())
}

fn unpack_asaka(directory: &Path) -> Result<()> {
    let mut archives = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "zip") {
            archives.push(path);
        }
    }
    if archives.is_empty() && directory.join("routes.txt").is_file() {
        return Ok(());
    }
    ensure!(archives.len() == 1, "朝霞市の配布ZIPの構成が変更された");
    let mut archive = zip::ZipArchive::new(fs::File::open(&archives[0])?)?;
    for name in [
        "routes.txt",
        "stops.txt",
        "trips.txt",
        "stop_times.txt",
        "translations.txt",
    ] {
        let mut entry = match archive.by_name(name) {
            Err(zip::result::ZipError::FileNotFound) if name == "translations.txt" => continue,
            result => result?,
        };
        let mut output = fs::File::create(directory.join(name))?;
        std::io::copy(&mut entry, &mut output)?;
    }
    Ok(())
}

fn normalize_daito(directory: &Path) -> Result<()> {
    let path = directory.join("trips.txt");
    let bytes = fs::read(&path)?;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => std::borrow::Cow::Borrowed(text),
        Err(_) => encoding_rs::SHIFT_JIS
            .decode_without_bom_handling_and_without_replacement(&bytes)
            .context("大東市 trips.txt を Shift_JIS として変換できない")?,
    };
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(text.as_bytes());
    let headers = reader.headers()?.clone();
    ensure!(
        headers.iter().eq([
            "route_id",
            "service_id",
            "trip_id",
            "trip_headsign",
            "direction_id",
            "block_id",
            "shape_id"
        ]),
        "大東市 trips.txt のヘッダーが変更された"
    );
    let mut trips = csv::Writer::from_writer(Vec::new());
    trips.write_record(&headers)?;
    for record in reader.records() {
        let mut record = record?;
        ensure!(
            record.len() == 5 || record.len() == 7,
            "大東市 trips.txt の列数が想定外"
        );
        while record.len() < 7 {
            record.push_field("");
        }
        trips.write_record(&record)?;
    }
    let trips = trips.into_inner()?;

    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_path(directory.join("stops.txt"))?;
    let headers = reader.headers()?.clone();
    ensure!(
        headers.iter().eq([
            "stop_id",
            "stop_name",
            "platform_code",
            "stop_lat",
            "stop_lon",
            "zone_id",
            "location_type",
            "parent_station"
        ]),
        "大東市 stops.txt のヘッダーが変更された"
    );
    let mut stops = csv::Writer::from_writer(Vec::new());
    stops.write_record(&headers)?;
    for record in reader.records() {
        let record = record?;
        if record.len() == 8 {
            stops.write_record(&record)?;
        } else {
            // 原本の3行だけが小数点をカンマで記載しており、座標が4列に分裂している。
            ensure!(
                record.len() == 10
                    && matches!(record.get(0), Some("S53" | "S53_1" | "S53_2"))
                    && record.get(1) == Some("総合文化センター")
                    && record.get(3) == Some(" 34")
                    && record.get(4) == Some("704536")
                    && record.get(5) == Some("135")
                    && record.get(6) == Some("6238244"),
                "大東市 stops.txt に未確認の不正な行がある"
            );
            stops.write_record([
                &record[0],
                &record[1],
                &record[2],
                "34.704536",
                "135.6238244",
                &record[7],
                &record[8],
                &record[9],
            ])?;
        }
    }
    let stops = stops.into_inner()?;
    // 両ファイルの検証が終わるまで原本を変更しない。
    // 書き込み失敗でキャッシュを切り詰めないよう、両方を準備してから置き換える。
    // rename 間で失敗しても各ファイルは完全で、正規化は再実行できる。
    let stops_path = directory.join("stops.txt");
    let trips_tmp = path.with_extension("txt.tmp");
    let stops_tmp = stops_path.with_extension("txt.tmp");
    fs::write(&trips_tmp, trips)?;
    fs::write(&stops_tmp, stops)?;
    fs::rename(&trips_tmp, path)?;
    fs::rename(&stops_tmp, stops_path)?;
    Ok(())
}
