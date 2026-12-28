//! station_station_types.csv と connections.csv を固定長バイナリへ事前変換する。
//!
//! 停車順の公開 ID を保持し、単一路線のバス系統は路線単位で Static Assets にまとめる。
//!
//! connections (隣り合う駅のあいだの線路の長さ) は駅の組で並べた 1 行 = i32 x 3 に
//! しておき、ランタイムは索引を作らずに二分探索で引く。

#[path = "src/pack_bus_licenses.rs"]
mod pack_bus_licenses;
#[path = "src/pack_services.rs"]
mod pack_services;
#[path = "src/station_data.rs"]
mod station_data;
use station_data::{StationDetails, StationPlace, StationRecord, StationText};
use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    io::Write,
    path::Path,
    path::PathBuf,
};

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

    pack_bus_licenses::write(&out_dir);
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
    println!("cargo:rerun-if-changed=src/pack_services.rs");
    println!("cargo:rerun-if-changed=src/station_data.rs");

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

    let mut rows = Vec::new();
    let mut first_groups = HashMap::new();
    let mut expected_id = 0i32;
    for record in reader.records() {
        let record = record.expect("invalid service row");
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
        let group = num(&record, i_group);
        if group != NULL_I32 {
            first_groups.entry(station_cd).or_insert(group);
        }
        rows.push([
            station_cd,
            type_cd,
            group,
            num(&record, i_pass),
            expected_id,
        ]);
    }
    let bus_lines = pack_stations(&out_dir, &first_groups).expect("pack station index");
    pack_services::write(&out_dir, rows, &bus_lines).expect("pack service tables");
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

/// Intern fixed-width rows by their encoded bytes. For coordinates this keeps
/// the exact f64 bits, including the sign of zero.
#[derive(Default)]
struct PackedTable {
    ids: HashMap<Box<[u8]>, u32>,
    bytes: Vec<u8>,
}

impl PackedTable {
    fn intern<T: bytemuck::Pod>(&mut self, row: &T) -> u32 {
        let bytes = bytemuck::bytes_of(row);
        if let Some(&id) = self.ids.get(bytes) {
            return id;
        }
        let id = u32::try_from(self.ids.len()).expect("station table exceeds u32 IDs");
        self.ids.insert(bytes.into(), id);
        self.bytes.extend_from_slice(bytes);
        id
    }
}

/// Write only occupied cells so an outlying coordinate costs one entry.
fn pack_grid(
    out: &Path,
    name: &str,
    cells: BTreeMap<(i32, i32), Vec<u32>>,
    word: impl Fn(u32) -> u32,
) -> std::io::Result<()> {
    let mut directory =
        std::io::BufWriter::new(fs::File::create(out.join(format!("{name}.cells")))?);
    let mut items = std::io::BufWriter::new(fs::File::create(out.join(format!("{name}.items")))?);
    let mut bounds = station_data::GridBounds::default();
    let mut start = 0u32;
    for ((lat, lon), rows) in cells {
        if start == 0 {
            bounds.min_lat = lat;
            bounds.min_lon = lon;
            bounds.max_lon = lon;
        }
        bounds.max_lat = lat;
        bounds.min_lon = bounds.min_lon.min(lon);
        bounds.max_lon = bounds.max_lon.max(lon);
        let cell = station_data::GridCell {
            lat: word(lat as u32) as i32,
            lon: word(lon as u32) as i32,
            start: word(start),
        };
        directory.write_all(bytemuck::bytes_of(&cell))?;
        for row in rows {
            items.write_all(&word(row).to_ne_bytes())?;
            start += 1;
        }
    }
    directory.flush()?;
    items.flush()?;
    fs::write(
        out.join(format!("{name}.bounds")),
        bytemuck::bytes_of(&station_data::GridBounds {
            min_lat: word(bounds.min_lat as u32) as i32,
            max_lat: word(bounds.max_lat as u32) as i32,
            min_lon: word(bounds.min_lon as u32) as i32,
            max_lon: word(bounds.max_lon as u32) as i32,
        }),
    )
}

fn pack_stations(
    out: &Path,
    first_groups: &HashMap<i32, i32>,
) -> Result<HashMap<i32, i32>, Box<dyn std::error::Error>> {
    let mut bus_lines = HashMap::new();
    let mut input = csv::Reader::from_path(out.join("stations.csv"))?;
    let headers = input.headers()?.clone();
    let col = |name| headers.iter().position(|h| h.trim() == name);
    let required = |name| col(name).unwrap_or_else(|| panic!("stations CSV requires {name}"));
    let [station_cd, group, lat, lon, name, kana] = [
        "station_cd",
        "station_g_cd",
        "lat",
        "lon",
        "station_name",
        "station_name_k",
    ]
    .map(required);
    let [line, sort, pref, status, transport] =
        ["line_cd", "e_sort", "pref_cd", "e_status", "transport_type"].map(col);
    let [roman, search, chinese, korean, platform] = [
        "station_name_r",
        "station_name_rn",
        "station_name_zh",
        "station_name_ko",
        "platform_code",
    ]
    .map(col);
    let [number1, number2, number3, number4, code, post, address, opened, closed] = [
        "station_number1",
        "station_number2",
        "station_number3",
        "station_number4",
        "three_letter_code",
        "post",
        "address",
        "open_ymd",
        "close_ymd",
    ]
    .map(col);

    // Cargo runs build.rs on the host, while the tables are borrowed as typed
    // slices on the target. Convert at the point where a scalar enters a row.
    let little_endian = env::var("CARGO_CFG_TARGET_ENDIAN")? == "little";
    let word = |v: u32| if little_endian { v.to_le() } else { v.to_be() };
    let signed = |v: i32| word(v as u32) as i32;
    let coordinate = |v: f64| {
        let bits = v.to_bits();
        f64::from_bits(if little_endian {
            bits.to_le()
        } else {
            bits.to_be()
        })
    };
    let mut string_ids = HashMap::from([(String::new(), 0u32)]);
    let mut strings = String::new();
    let mut ends = vec![0u32];
    let mut text = |value: &str| {
        let id = string_ids.get(value).copied().unwrap_or_else(|| {
            let id = u32::try_from(ends.len()).expect("too many station strings");
            strings.push_str(value);
            ends.push(u32::try_from(strings.len()).expect("station strings exceed 4 GiB"));
            string_ids.insert(value.to_owned(), id);
            id
        });
        StationText(word(id))
    };

    let mut names = PackedTable::default();
    let mut details = PackedTable::default();
    let mut places = PackedTable::default();
    let mut rows = std::io::BufWriter::new(fs::File::create(out.join("stations.rows"))?);
    let mut grids = [BTreeMap::new(), BTreeMap::new()];
    let mut station_keys = Vec::new();
    for record in input.records() {
        let r = record?;
        let field = |col: Option<usize>| col.and_then(|i| r.get(i)).unwrap_or("");
        let num = |col| field(col).trim().parse::<i32>().ok();
        let (Some(cd), Some(group_cd), Ok(latitude), Ok(longitude)) = (
            num(Some(station_cd)),
            num(Some(group)),
            r[lat].trim().parse(),
            r[lon].trim().parse(),
        ) else {
            continue;
        };
        if num(transport) == Some(1) {
            bus_lines.insert(cd, num(line).unwrap_or(0));
        } else {
            bus_lines.remove(&cd);
        }
        let name_set = names.intern(&[
            text(&r[kana]),
            text(field(roman).trim()),
            text(&field(search).trim().to_lowercase()),
            text(field(chinese).trim()),
            text(field(korean).trim()),
        ]);
        let detail_id = details.intern(&StationDetails {
            station_number1: text(field(number1).trim()),
            station_number2: text(field(number2).trim()),
            station_number3: text(field(number3).trim()),
            station_number4: text(field(number4).trim()),
            three_letter_code: text(field(code).trim()),
            postal_code: text(field(post)),
            address: text(field(address)),
            opened_at: text(field(opened)),
            closed_at: text(field(closed)),
        });
        let number = |col| signed(num(col).unwrap_or(0));
        let place = places.intern(&StationPlace {
            lat: coordinate(latitude),
            lon: coordinate(longitude),
            station_g_cd: signed(group_cd),
            pref_cd: number(pref),
            e_status: number(status),
            transport: number(transport),
            name: text(&r[name]),
            name_set: word(name_set),
            platform_code: text(field(platform).trim()),
            details: word(detail_id),
        });
        if num(status).unwrap_or(0) == 0 && station_data::indexable_coords(latitude, longitude) {
            let cell = (
                station_data::cell_index(latitude),
                station_data::cell_index(longitude),
            );
            grids[usize::from(num(transport) == Some(1))]
                .entry(cell)
                .or_insert_with(Vec::new)
                .push(u32::try_from(station_keys.len())?);
        }
        station_keys.push([cd, group_cd, num(line).unwrap_or(0)]);
        rows.write_all(bytemuck::bytes_of(&StationRecord {
            station_cd: signed(cd),
            line_cd: number(line),
            e_sort: number(sort),
            place: word(place),
            first_group: signed(*first_groups.get(&cd).unwrap_or(&NULL_I32)),
        }))?;
    }
    rows.flush()?;
    for (name, cells) in ["rail", "bus"].into_iter().zip(grids) {
        pack_grid(out, name, cells, word)?;
    }
    for (column, name) in ["station", "group", "line"].into_iter().enumerate() {
        let mut order: Vec<u32> = (0..u32::try_from(station_keys.len())?).collect();
        order.sort_unstable_by_key(|&i| (station_keys[i as usize][column], i));
        let mut file =
            std::io::BufWriter::new(fs::File::create(out.join(format!("stations.{name}.idx")))?);
        for row in order {
            file.write_all(&word(row).to_ne_bytes())?;
        }
        file.flush()?;
    }
    fs::write(out.join("stations.places"), places.bytes)?;
    fs::write(out.join("stations.details"), details.bytes)?;
    fs::write(out.join("stations.names"), names.bytes)?;
    fs::write(out.join("stations.strings"), strings)?;
    fs::write(
        out.join("stations.ends"),
        ends.into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    )?;
    Ok(bus_lines)
}
