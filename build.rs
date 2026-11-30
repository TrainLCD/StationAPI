//! station_station_types.csv と connections.csv を固定長バイナリへ事前変換する。
//!
//! station_station_types は 41,250 行あり、isolate 起動時の CSV パースが
//! コールドスタートの大半を占める。全列が整数なので 1 行 = i32 x 4 の固定長に
//! しておけば、ランタイムではスライスを読むだけで済む。
//!
//! connections (隣り合う駅のあいだの線路の長さ) は駅の組で並べた 1 行 = i32 x 3 に
//! しておき、ランタイムは索引を作らずに二分探索で引く。

use std::{env, fs, path::Path, path::PathBuf};

/// CSV に NULL 表現が無いため、欠損値を i32::MIN で表す
const NULL_I32: i32 = i32::MIN;

/// Workers が読む CSV を OUT_DIR へ集める。
///
/// generated/ があればそれを使う。無ければ data/*.csv にフォールバックする。
/// generated は preprocessor が組み立てたもので、data/*.csv には無い
/// 各駅停車の生成系統や、GTFS 由来のバス停・バス路線を含む。
fn stage_csv(out_dir: &Path, name: &str, fallback: &str) -> bool {
    let generated = Path::new("generated").join(name);
    println!("cargo:rerun-if-changed=generated/{name}");
    println!("cargo:rerun-if-changed={fallback}");

    let (src, from_generated) = if generated.is_file() {
        (generated, true)
    } else {
        (PathBuf::from(fallback), false)
    };
    fs::copy(&src, out_dir.join(name))
        .unwrap_or_else(|e| panic!("{} を配置できない: {e}", src.display()));
    from_generated
}

fn main() {
    // 本番と同じデータを使うには preprocessor の出力が要る。preprocessor は
    // 列車種別を持たない路線へ各駅停車の系統を補う (約2,400行)。この行は
    // data/*.csv に存在しないため、CSV を直接読むと 2,268 駅の
    // has_train_types が false になり本番と挙動がずれる。
    //
    // CI では `cargo run --profile tool -p stationapi-preprocessor` で generated/ を
    // 作り、それをここで優先して読む。
    let generated = Path::new("generated/station_station_types.csv");
    let fallback = Path::new("data/5!station_station_types.csv");
    let (csv_path, has_generated) = if generated.is_file() {
        (generated, true)
    } else {
        println!(
            "cargo:warning=generated/station_station_types.csv が無いため \
             data/5!station_station_types.csv を使用します。生成される各駅停車の系統が \
             含まれないため、本番と挙動が異なります"
        );
        (fallback, false)
    };
    let csv_path = csv_path.to_string_lossy().to_string();
    println!("cargo:rerun-if-changed={csv_path}");
    println!("cargo:rerun-if-changed=generated/station_station_types.csv");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    let staged = [
        stage_csv(&out_dir, "stations.csv", "data/3!stations.csv"),
        stage_csv(&out_dir, "lines.csv", "data/2!lines.csv"),
        stage_csv(&out_dir, "companies.csv", "data/1!companies.csv"),
        stage_csv(&out_dir, "types.csv", "data/4!types.csv"),
        stage_csv(&out_dir, "aliases.csv", "data/6!aliases.csv"),
        stage_csv(&out_dir, "line_aliases.csv", "data/7!line_aliases.csv"),
        stage_csv(&out_dir, "connections.csv", "data/8!connections.csv"),
        // station_station_types は下の sst 変換でも参照するが、
        // 混在判定に含めるためここでも存在を見る
        Path::new("generated/station_station_types.csv").is_file(),
    ];
    // 混在を許すと、例えば generated の station_station_types だけが入り
    // stations が data/*.csv のままになる。生成された系統の station_cd が
    // 駅索引に存在せず、列車種別が欠落した Worker が出来上がってしまう。
    // cargo:warning は CI で見落とされるため、混在はビルドを止める。
    let generated_count = staged.iter().filter(|v| **v).count();
    if generated_count != 0 && generated_count != staged.len() {
        panic!(
            "generated が {} / {} ファイルしかありません。\n\
             生成物と data/*.csv が混ざるとデータが不整合になります。\n\
             `cargo run --profile tool -p stationapi-preprocessor` で全テーブルを書き出すか、\n\
             generated を削除して data/*.csv だけを使ってください。",
            generated_count,
            staged.len()
        );
    }
    pack_stations(&out_dir).expect("pack station index");

    // どちらのデータを埋め込んだか。所要時間のベンチマーク (src/travel_times.rs) の
    // 記録は生成データで作るので、data/*.csv のときは記録と比べない
    println!(
        "cargo:rustc-env=STATIONAPI_EMBEDDED_DATA={}",
        if generated_count == 0 {
            "data"
        } else {
            "generated"
        }
    );
    if generated_count == 0 {
        println!(
            "cargo:warning=generated が無いため data/*.csv を使用します。\
             生成される各駅停車の系統や GTFS 由来のバスデータが含まれないため、\
             本番と挙動が異なります"
        );
    }
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_path(&csv_path)
        .expect("station_station_types.csv を開けない");

    let headers = reader.headers().expect("ヘッダを読めない").clone();
    let col = |name: &str| headers.iter().position(|h| h.trim() == name);
    let (Some(i_station), Some(i_type)) = (col("station_cd"), col("type_cd")) else {
        panic!("station_cd / type_cd 列が見つからない");
    };
    let i_group = col("line_group_cd");
    let i_pass = col("pass");
    // 生成物は SERIAL 採番後の実 id を持つ。CSV は "DEFAULT" なので行順で採番する。
    let i_id = if has_generated { col("id") } else { None };

    let num = |r: &csv::StringRecord, i: Option<usize>| -> i32 {
        i.and_then(|i| r.get(i))
            .and_then(|v| v.trim().parse::<i32>().ok())
            .unwrap_or(NULL_I32)
    };

    let mut out: Vec<u8> = Vec::with_capacity(45_000 * 16);
    let mut expected_id = 0i32;
    for record in reader.records().flatten() {
        let station_cd = num(&record, Some(i_station));
        let type_cd = num(&record, Some(i_type));
        // ランタイム側の CSV パースと同じく、必須列が壊れている行は落とす
        if station_cd == NULL_I32 || type_cd == NULL_I32 {
            continue;
        }
        // ランタイムは行順で id を振り直すため、生成物の id が連番でなければ
        // 停車順序がずれる。ずれていたらビルドを止める。
        expected_id += 1;
        if let Some(i) = i_id {
            let actual = num(&record, Some(i));
            assert_eq!(
                actual, expected_id,
                "station_station_types.id が連番ではない (期待 {expected_id}, 実際 {actual})"
            );
        }
        for value in [
            station_cd,
            type_cd,
            num(&record, i_group),
            num(&record, i_pass),
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }

    // Store row numbers sorted by key, then input order (the public stop order).
    for (file, column) in [("sst.station.idx", 0), ("sst.group.idx", 2)] {
        let rows = out.as_chunks::<16>().0;
        let key = |i: u32| {
            let start = column * 4;
            i32::from_le_bytes(rows[i as usize][start..start + 4].try_into().unwrap())
        };
        let mut ids: Vec<_> = (0..u32::try_from(rows.len()).unwrap())
            .filter(|&i| key(i) != NULL_I32)
            .collect();
        ids.sort_unstable_by_key(|&i| (key(i), i));
        fs::write(
            out_dir.join(file),
            ids.into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .expect("write SST lookup index");
    }
    fs::write(out_dir.join("sst.bin"), &out).expect("sst.bin を書けない");
    println!("cargo:warning=sst.bin: {} 行", out.len() / 16);

    write_connections(&out_dir);
}

/// connections.csv を (station_cd1, station_cd2, 整数メートル) の固定長バイナリへ
/// 変換する。組は小さい station_cd を先にして昇順に並べる (ランタイムの二分探索用)。
///
/// data/8!connections.csv へフォールバックした場合は手入力の行だけになる。
/// 並びや値の書式が生成物と違ってもよいよう、ここで正規化する。
fn write_connections(out_dir: &Path) {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_path(out_dir.join("connections.csv"))
        .expect("connections.csv を開けない");
    let headers = reader.headers().expect("ヘッダを読めない").clone();
    let col = |name: &str| {
        headers
            .iter()
            .position(|h| h.trim() == name)
            .unwrap_or_else(|| panic!("connections.csv に {name} 列が無い"))
    };
    let (i_a, i_b, i_distance) = (col("station_cd1"), col("station_cd2"), col("distance"));

    let mut rows: Vec<(i32, i32, i32)> = Vec::new();
    for record in reader.records() {
        let record = record.expect("connections.csv の行を読めない");
        let parse = |i: usize| record.get(i).map(str::trim).unwrap_or("");
        let (Ok(a), Ok(b)) = (parse(i_a).parse::<i32>(), parse(i_b).parse::<i32>()) else {
            panic!("connections.csv の駅コードが整数ではない: {record:?}");
        };
        let distance = parse(i_distance)
            .parse::<f64>()
            .ok()
            .filter(|d| d.is_finite() && *d >= 0.0 && *d <= i32::MAX as f64)
            .unwrap_or_else(|| panic!("connections.csv の distance が不正: {record:?}"));
        rows.push((a.min(b), a.max(b), distance.round() as i32));
    }
    rows.sort_unstable();
    for w in rows.windows(2) {
        assert!(
            (w[0].0, w[0].1) != (w[1].0, w[1].1),
            "connections.csv に同じ駅の組が 2 行ある: {} - {}",
            w[0].0,
            w[0].1
        );
    }

    let mut out: Vec<u8> = Vec::with_capacity(rows.len() * 12);
    for (a, b, distance) in &rows {
        for value in [*a, *b, *distance] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    fs::write(out_dir.join("connections.bin"), &out).expect("connections.bin を書けない");
    println!("cargo:warning=connections.bin: {} 行", rows.len());
}

/// Keep one UTF-8 copy of each station string across all routes and languages.
/// ID zero denotes the empty string, including absent optional columns.
fn pack_stations(out: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use std::borrow::Cow;
    use std::collections::HashMap;

    let mut input = csv::Reader::from_path(out.join("stations.csv"))?;
    let headers = input.headers()?.clone();
    let encoder = flate2::write::ZlibEncoder::new(
        fs::File::create(out.join("stations.csv.zlib"))?,
        flate2::Compression::default(),
    );
    let mut records = csv::Writer::from_writer(encoder);
    let name_columns = [
        "station_name_k",
        "station_name_r",
        "station_name_rn",
        "station_name_zh",
        "station_name_ko",
    ];
    let name_slots: Vec<_> = headers
        .iter()
        .map(|header| name_columns.iter().position(|name| *name == header.trim()))
        .collect();
    assert!(
        name_slots.contains(&Some(0)),
        "stations CSV requires station_name_k"
    );
    records.write_record(
        headers
            .iter()
            .zip(&name_slots)
            .filter_map(|(header, slot)| slot.is_none().then_some(header))
            .chain(["name_set"]),
    )?;
    let mut name_ids = HashMap::<[u32; 5], u32>::new();
    let mut names = Vec::new();
    let mut ids = HashMap::from([(String::new(), 0u32)]);
    let mut strings = String::new();
    let mut ends = vec![0u32];
    let mut count = 0usize;
    for record in input.records() {
        let record = record?;
        let mut name_set = [0u32; 5];
        for ((header, value), slot) in headers.iter().zip(record.iter()).zip(&name_slots) {
            let value: Cow<'_, str> = match header.trim() {
                "station_name" | "station_name_k" | "post" | "address" | "open_ymd"
                | "close_ymd" => value.into(),
                "station_name_rn" => value.trim().to_lowercase().into(),
                "station_name_r" | "station_name_zh" | "station_name_ko" | "station_number1"
                | "station_number2" | "station_number3" | "station_number4"
                | "three_letter_code" | "platform_code" => value.trim().into(),
                _ => {
                    records.write_field(value)?;
                    continue;
                }
            };
            let id = match ids.get(value.as_ref()) {
                Some(&id) => id,
                None => {
                    let id = u32::try_from(ends.len())?;
                    strings.push_str(&value);
                    ends.push(u32::try_from(strings.len())?);
                    ids.insert(value.into_owned(), id);
                    id
                }
            };
            if let Some(slot) = slot {
                name_set[*slot] = id;
            } else {
                records.write_field(id.to_string())?;
            }
        }
        let next = u32::try_from(name_ids.len())?;
        let id = name_ids.entry(name_set).or_insert_with(|| {
            names.extend(name_set.into_iter().flat_map(u32::to_le_bytes));
            next
        });
        records.write_field(id.to_string())?;
        records.write_record(None::<&[u8]>)?;
        count += 1;
    }
    records.into_inner()?.finish()?;
    fs::write(out.join("stations.names"), names)?;
    fs::write(out.join("stations.strings"), strings)?;
    fs::write(
        out.join("stations.ends"),
        ends.into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    )?;
    println!("cargo:rustc-env=STATION_RECORD_COUNT={count}");
    Ok(())
}
