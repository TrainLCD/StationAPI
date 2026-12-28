//! 配布元が修正するまで、確認済みのフィード固有の形式不備だけを補正する。
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{fs, path::Path};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Normalization {
    TsukubaCsv,
    #[serde(rename = "daito_2026")]
    Daito2026,
    TsubataCsv,
    AsakaNestedZip,
    SabaeShiftJis,
    #[serde(rename = "isesaki_aozora_2026")]
    IsesakiAozora2026,
    EiheijiCsv,
    MihamaCsv,
}

impl Normalization {
    pub(super) fn prepare(self, directory: &Path) -> Result<()> {
        match self {
            Self::TsukubaCsv => normalize_tsukuba(directory),
            Self::AsakaNestedZip => unpack_asaka(directory),
            Self::TsubataCsv => normalize_tsubata(directory),
            Self::Daito2026 => normalize_daito(directory),
            Self::SabaeShiftJis => normalize_sabae(directory),
            Self::IsesakiAozora2026 => normalize_isesaki_aozora(directory),
            Self::EiheijiCsv => normalize_eiheiji(directory),
            Self::MihamaCsv => normalize_mihama(directory),
        }
    }
}

/// つくば市の配布ZIPでは一部のGTFSテーブルに .csv 拡張子が付く。
fn normalize_tsukuba(directory: &Path) -> Result<()> {
    for table in ["trips", "stop_times", "translations"] {
        let source = directory.join(format!("{table}.csv"));
        let target = directory.join(format!("{table}.txt"));
        if !target.exists() && source.is_file() {
            fs::rename(source, target)?;
        }
    }
    Ok(())
}

/// 市の時刻表で南巡回と確認した8便が、北巡回の route_id を参照している。
/// 停車順の検証で南巡回を失わないよう、当該版の既知の便だけを付け替える。
fn normalize_isesaki_aozora(directory: &Path) -> Result<()> {
    #[derive(Deserialize)]
    struct FeedInfo {
        feed_version: String,
    }
    let mut info = csv::Reader::from_path(directory.join("feed_info.txt"))?;
    let edition = info
        .deserialize::<FeedInfo>()
        .next()
        .context("伊勢崎市の版情報がない")??;
    if edition.feed_version != "20260617_001" {
        return Ok(());
    }

    let path = directory.join("trips.txt");
    let mut reader = csv::Reader::from_path(&path)?;
    let headers = reader.headers()?;
    ensure!(
        headers.iter().eq([
            "route_id",
            "service_id",
            "trip_id",
            "trip_headsign",
            "shape_id"
        ]),
        "伊勢崎市 trips.txt のヘッダーが変更された"
    );
    let mut trips = csv::Writer::from_writer(tempfile::NamedTempFile::new_in(directory)?);
    trips.write_record(headers)?;
    let mut expected: std::collections::HashSet<_> =
        (2..=8).map(|n| format!("TRP_000013_毎日{n:03}")).collect();
    expected.insert("TRP_000013_平日001".to_owned());
    let mut changed = false;
    for row in reader.records() {
        let row = row?;
        if row[2].starts_with("TRP_000013_") {
            ensure!(
                matches!(&row[0], "ROT_000012" | "ROT_000013")
                    && &row[4] == "PHS_013001"
                    && expected.remove(&row[2]),
                "伊勢崎駅南巡回バスの便が想定外: {}",
                &row[2]
            );
            changed |= &row[0] == "ROT_000012";
            trips.write_record(std::iter::once("ROT_000013").chain(row.iter().skip(1)))?;
        } else {
            trips.write_record(&row)?;
        }
    }
    ensure!(
        expected.is_empty(),
        "伊勢崎駅南巡回バスの便構成が変更された"
    );
    if changed {
        trips.into_inner()?.persist(path)?;
    }
    Ok(())
}

/// 津幡町の配布ZIPでは一部のGTFSテーブルに .csv 拡張子が付く。
fn normalize_tsubata(directory: &Path) -> Result<()> {
    for table in [
        "stop_times",
        "calendar",
        "calendar_dates",
        "fare_rules",
        "shapes",
        "translations",
    ] {
        let source = directory.join(format!("{table}.csv"));
        let target = directory.join(format!("{table}.txt"));
        if !target.exists() && source.is_file() {
            fs::rename(source, target)?;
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

/// 永平寺町の配布ZIPでは一部のGTFSテーブルに .csv 拡張子が付く。
fn normalize_eiheiji(directory: &Path) -> Result<()> {
    for table in ["stop_times", "calendar_dates", "calendar", "translations"] {
        let source = directory.join(format!("{table}.csv"));
        let target = directory.join(format!("{table}.txt"));
        if !target.exists() && source.is_file() {
            fs::rename(source, target)?;
        }
    }
    Ok(())
}

/// 美浜町の配布ZIPでは一部のGTFSテーブルに .csv 拡張子が付く。
fn normalize_mihama(directory: &Path) -> Result<()> {
    for table in ["routes", "calendar_dates"] {
        let source = directory.join(format!("{table}.csv"));
        let target = directory.join(format!("{table}.txt"));
        if !target.exists() && source.is_file() {
            fs::rename(source, target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isesaki_repairs_only_the_known_south_loop_trips() {
        let dir = tempfile::tempdir().unwrap();
        let info = dir.path().join("feed_info.txt");
        let trips = dir.path().join("trips.txt");
        let mut original = String::from(
            "route_id,service_id,trip_id,trip_headsign,shape_id\n\
             ROT_000012,毎日,TRP_000012_毎日002,伊勢崎駅南口,PHS_012001\n\
             ROT_000012,平日,TRP_000013_平日001,伊勢崎駅南口,PHS_013001\n",
        );
        for n in 2..=8 {
            original.push_str(&format!(
                "ROT_000012,毎日,TRP_000013_毎日{n:03},伊勢崎駅南口,PHS_013001\n"
            ));
        }
        fs::write(&trips, &original).unwrap();
        fs::write(&info, "feed_version\n20270101_001\n").unwrap();
        normalize_isesaki_aozora(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&trips).unwrap(), original);

        fs::write(&info, "feed_version\n20260617_001\n").unwrap();
        let unexpected = original.replace("TRP_000013_毎日008", "TRP_000013_毎日009");
        fs::write(&trips, &unexpected).unwrap();
        assert!(normalize_isesaki_aozora(dir.path()).is_err());
        assert_eq!(fs::read_to_string(&trips).unwrap(), unexpected);

        fs::write(&trips, &original).unwrap();
        let corrected = original
            .replace("ROT_000012,平日", "ROT_000013,平日")
            .replace("ROT_000012,毎日,TRP_000013", "ROT_000013,毎日,TRP_000013");
        for _ in 0..2 {
            normalize_isesaki_aozora(dir.path()).unwrap();
            assert_eq!(fs::read_to_string(&trips).unwrap(), corrected);
        }
    }
}
