//! CSV をバイナリに埋め込み、isolate 起動時に一度だけパースしてメモリに保持する。
//! 検索は全件走査と HashMap 参照で行う。

use stationapi::domain::entity::company::Company;
use stationapi::domain::entity::gtfs::TransportType;
use stationapi::domain::entity::line::Line;
use stationapi::domain::entity::station::Station;
use stationapi::domain::normalize::normalize_for_search;
use stationapi::model::StopCondition;
use std::collections::HashMap;
use std::sync::OnceLock;

const STATIONS_ZLIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/stations.csv.zlib"));
const LINES_CSV: &str = include_str!(concat!(env!("OUT_DIR"), "/lines.csv"));
const COMPANIES_CSV: &str = include_str!(concat!(env!("OUT_DIR"), "/companies.csv"));

// ---------------------------------------------------------------- CSV ヘルパー

struct Cols {
    headers: csv::StringRecord,
}

impl Cols {
    fn of(headers: &csv::StringRecord) -> Self {
        Self {
            headers: headers.clone(),
        }
    }
    fn at(&self, name: &str) -> Option<usize> {
        self.headers.iter().position(|h| h.trim() == name)
    }
}

fn text(r: &csv::StringRecord, i: Option<usize>) -> String {
    i.and_then(|i| r.get(i)).unwrap_or("").to_string()
}

/// 空文字は NULL 相当として扱う (CSV には NULL 表現がないため)
fn opt_text(r: &csv::StringRecord, i: Option<usize>) -> Option<String> {
    i.and_then(|i| r.get(i))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn opt_i32(r: &csv::StringRecord, i: Option<usize>) -> Option<i32> {
    i.and_then(|i| r.get(i)).and_then(|v| v.trim().parse().ok())
}

fn i32_or(r: &csv::StringRecord, i: Option<usize>, default: i32) -> i32 {
    opt_i32(r, i).unwrap_or(default)
}

fn opt_f64(r: &csv::StringRecord, i: Option<usize>) -> Option<f64> {
    i.and_then(|i| r.get(i)).and_then(|v| v.trim().parse().ok())
}

fn reader(csv_text: &'static str) -> csv::Reader<&'static [u8]> {
    csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(csv_text.as_bytes())
}

// ---------------------------------------------------------------- 駅

/// ID into the build-time station string table. Zero is the empty string.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct StationText(u32);

impl StationText {
    fn read(row: &csv::StringRecord, column: Option<usize>) -> Self {
        Self(
            column
                .and_then(|i| row.get(i))
                .map_or(0, |v| v.parse().expect("packed station string ID")),
        )
    }

    fn as_str(self) -> &'static str {
        const TEXT: &str = include_str!(concat!(env!("OUT_DIR"), "/stations.strings"));
        const ENDS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/stations.ends"));
        if self.0 == 0 {
            return "";
        }
        let pos = self.0 as usize * 4;
        let start = u32::from_le_bytes(ENDS[pos - 4..pos].try_into().unwrap()) as usize;
        let end = u32::from_le_bytes(ENDS[pos..pos + 4].try_into().unwrap()) as usize;
        &TEXT[start..end]
    }

    fn optional(self) -> Option<&'static str> {
        (self.0 != 0).then(|| self.as_str())
    }
}

// Most bus rows have no station numbers, postal address or opening dates.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct StationDetails {
    station_number1: StationText,
    station_number2: StationText,
    station_number3: StationText,
    station_number4: StationText,
    three_letter_code: StationText,
    postal_code: StationText,
    address: StationText,
    opened_at: StationText,
    closed_at: StationText,
}

/// 検索に必要な列だけを持つ軽量レコード。
/// Station エンティティ (65 フィールド) は応答生成時にのみ組み立てる。
pub struct StationRecord {
    pub station_cd: i32,
    pub station_g_cd: i32,
    details: Option<Box<StationDetails>>,
    name: StationText,
    name_set: u32,
    platform_code: StationText,
    pub line_cd: i32,
    pub pref_cd: i32,
    pub lat: f64,
    pub lon: f64,
    pub e_status: i32,
    pub e_sort: i32,
    /// 0 = 鉄道, 1 = バス。GTFS 統合後の DB から書き出した CSV に含まれる。
    /// data/*.csv にフォールバックした場合は列が無いので Rail 扱いになる。
    pub transport_type: TransportType,
}

impl StationRecord {
    /// Kana, romanization, lowercase search spelling, Chinese and Korean IDs, in build.rs order.
    fn names(&self) -> [StationText; 5] {
        const DATA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/stations.names"));
        let start = self.name_set as usize * 20;
        std::array::from_fn(|i| {
            let offset = start + i * 4;
            StationText(u32::from_le_bytes(
                DATA[offset..offset + 4].try_into().unwrap(),
            ))
        })
    }

    pub fn name(&self) -> &'static str {
        self.name.as_str()
    }

    /// 路線側の属性を埋めた Station を返す。
    /// 列車種別 (type_* / line_group_cd / pass) は UseCase 層が後から付与する。
    ///
    /// 路線名の 7 列は `line_aliases` / `aliases` による別名があればそちらを使う。
    pub fn to_entity(&self, line: Option<&Line>) -> Station {
        let [katakana, roman, _, chinese, korean] = self.names();
        let alias = alias_by_station(self.station_cd);
        let details = self.details.as_deref().copied().unwrap_or_default();
        // 別名が空なら路線の値へ落とし、それも空なら未設定にする。
        // 最後の空文字判定が無いと、路線名を持たないバス路線の駅で
        // null ではなく空文字が出る。
        let pick = |a: Option<&String>, l: Option<String>| -> Option<String> {
            a.cloned()
                .filter(|v| !v.is_empty())
                .or(l)
                .filter(|v| !v.is_empty())
        };
        Station {
            station_cd: self.station_cd,
            station_g_cd: self.station_g_cd,
            station_name: self.name.as_str().to_owned(),
            station_name_k: katakana.as_str().to_owned(),
            station_name_r: roman.optional().map(str::to_owned),
            station_name_zh: chinese.optional().map(str::to_owned),
            station_name_ko: korean.optional().map(str::to_owned),
            station_numbers: vec![],
            station_number1: details.station_number1.optional().map(str::to_owned),
            station_number2: details.station_number2.optional().map(str::to_owned),
            station_number3: details.station_number3.optional().map(str::to_owned),
            station_number4: details.station_number4.optional().map(str::to_owned),
            three_letter_code: details.three_letter_code.optional().map(str::to_owned),
            platform_code: self.platform_code.optional().map(str::to_owned),
            line_cd: self.line_cd,
            line: None,
            lines: vec![],
            pref_cd: self.pref_cd,
            post: details.postal_code.as_str().to_owned(),
            address: details.address.as_str().to_owned(),
            lon: self.lon,
            lat: self.lat,
            open_ymd: details.opened_at.as_str().to_owned(),
            close_ymd: details.closed_at.as_str().to_owned(),
            e_status: self.e_status,
            e_sort: self.e_sort,
            stop_condition: StopCondition::All,
            distance: None,
            track_distance_from_previous: None,
            train_type: None,
            has_train_types: false,
            company_cd: line.map(|l| l.company_cd),
            line_name: pick(
                alias.and_then(|a| a.line_name.as_ref()),
                line.map(|l| l.line_name.clone()),
            ),
            line_name_k: pick(
                alias.and_then(|a| a.line_name_k.as_ref()),
                line.map(|l| l.line_name_k.clone()),
            ),
            line_name_h: pick(
                alias.and_then(|a| a.line_name_h.as_ref()),
                line.map(|l| l.line_name_h.clone()),
            ),
            line_name_r: pick(
                alias.and_then(|a| a.line_name_r.as_ref()),
                line.and_then(|l| l.line_name_r.clone()),
            ),
            line_name_zh: pick(
                alias.and_then(|a| a.line_name_zh.as_ref()),
                line.and_then(|l| l.line_name_zh.clone()),
            ),
            line_name_ko: pick(
                alias.and_then(|a| a.line_name_ko.as_ref()),
                line.and_then(|l| l.line_name_ko.clone()),
            ),
            line_color_c: pick(
                alias.and_then(|a| a.line_color_c.as_ref()),
                line.and_then(|l| l.line_color_c.clone()),
            ),
            line_type: line.and_then(|l| l.line_type),
            line_symbol1: line.and_then(|l| l.line_symbol1.clone()),
            line_symbol2: line.and_then(|l| l.line_symbol2.clone()),
            line_symbol3: line.and_then(|l| l.line_symbol3.clone()),
            line_symbol4: line.and_then(|l| l.line_symbol4.clone()),
            line_symbol1_color: line.and_then(|l| l.line_symbol1_color.clone()),
            line_symbol2_color: line.and_then(|l| l.line_symbol2_color.clone()),
            line_symbol3_color: line.and_then(|l| l.line_symbol3_color.clone()),
            line_symbol4_color: line.and_then(|l| l.line_symbol4_color.clone()),
            line_symbol1_shape: line.and_then(|l| l.line_symbol1_shape.clone()),
            line_symbol2_shape: line.and_then(|l| l.line_symbol2_shape.clone()),
            line_symbol3_shape: line.and_then(|l| l.line_symbol3_shape.clone()),
            line_symbol4_shape: line.and_then(|l| l.line_symbol4_shape.clone()),
            average_distance: line.and_then(|l| l.average_distance),
            type_id: None,
            sst_id: None,
            type_cd: None,
            line_group_cd: None,
            pass: None,
            type_name: None,
            type_name_k: None,
            type_name_r: None,
            type_name_zh: None,
            type_name_ko: None,
            color: None,
            direction: None,
            kind: None,
            transport_type: self.transport_type,
        }
    }
}

static STATIONS: OnceLock<Vec<StationRecord>> = OnceLock::new();

pub fn stations() -> &'static [StationRecord] {
    STATIONS.get_or_init(build_stations)
}

fn build_stations() -> Vec<StationRecord> {
    let mut rdr = csv::Reader::from_reader(flate2::read::ZlibDecoder::new(STATIONS_ZLIB));
    let Ok(headers) = rdr.headers().cloned() else {
        return Vec::new();
    };
    let c = Cols::of(&headers);
    // 応答に出る列が欠けたまま索引を作ると、名前が空の駅が黙って並ぶ。
    // 生成 CSV は information_schema から列を取るので、DB のスキーマ変更が
    // そのまま伝播する。列名の変化を検出できるよう必須列を明示する。
    let (Some(i_cd), Some(i_gcd), Some(i_lat), Some(i_lon)) = (
        c.at("station_cd"),
        c.at("station_g_cd"),
        c.at("lat"),
        c.at("lon"),
    ) else {
        panic!("stations の CSV に station_cd / station_g_cd / lat / lon が必要です");
    };
    for required in ["station_name", "name_set"] {
        assert!(
            c.at(required).is_some(),
            "stations の CSV に {required} 列がありません"
        );
    }

    let i_station_number1 = c.at("station_number1");
    let i_station_number2 = c.at("station_number2");
    let i_station_number3 = c.at("station_number3");
    let i_station_number4 = c.at("station_number4");
    let i_three_letter_code = c.at("three_letter_code");
    let i_post = c.at("post");
    let i_address = c.at("address");
    let i_open_ymd = c.at("open_ymd");
    let i_close_ymd = c.at("close_ymd");
    let i_station_name = c.at("station_name");
    let i_name_set = c
        .at("name_set")
        .expect("stations の CSV に name_set 列がありません");
    let i_platform_code = c.at("platform_code");
    let i_line_cd = c.at("line_cd");
    let i_pref_cd = c.at("pref_cd");
    let i_e_status = c.at("e_status");
    let i_e_sort = c.at("e_sort");
    let i_transport_type = c.at("transport_type");

    let mut out = Vec::with_capacity(env!("STATION_RECORD_COUNT").parse().unwrap());
    let mut r = csv::StringRecord::new();
    while !rdr.is_done() {
        if !matches!(rdr.read_record(&mut r), Ok(true)) {
            continue;
        }
        // 座標か ID が壊れている行は索引に載せない
        let (Some(station_cd), Some(station_g_cd), Some(lat), Some(lon)) = (
            opt_i32(&r, Some(i_cd)),
            opt_i32(&r, Some(i_gcd)),
            opt_f64(&r, Some(i_lat)),
            opt_f64(&r, Some(i_lon)),
        ) else {
            continue;
        };
        let details = StationDetails {
            station_number1: StationText::read(&r, i_station_number1),
            station_number2: StationText::read(&r, i_station_number2),
            station_number3: StationText::read(&r, i_station_number3),
            station_number4: StationText::read(&r, i_station_number4),
            three_letter_code: StationText::read(&r, i_three_letter_code),
            postal_code: StationText::read(&r, i_post),
            address: StationText::read(&r, i_address),
            opened_at: StationText::read(&r, i_open_ymd),
            closed_at: StationText::read(&r, i_close_ymd),
        };
        out.push(StationRecord {
            details: (details != StationDetails::default()).then(|| Box::new(details)),
            station_cd,
            station_g_cd,
            name: StationText::read(&r, i_station_name),
            name_set: r[i_name_set].parse().expect("packed name set"),
            platform_code: StationText::read(&r, i_platform_code),
            line_cd: i32_or(&r, i_line_cd, 0),
            pref_cd: i32_or(&r, i_pref_cd, 0),
            lat,
            lon,
            e_status: i32_or(&r, i_e_status, 0),
            e_sort: i32_or(&r, i_e_sort, 0),
            transport_type: TransportType::from(i32_or(&r, i_transport_type, 0)),
        });
    }
    out
}

/// Sorted row numbers avoid one allocation per station group. The secondary
/// row number preserves source order for stations sharing a key.
fn station_rows(
    storage: &'static OnceLock<Vec<u32>>,
    key: fn(&StationRecord) -> i32,
    target: i32,
) -> impl DoubleEndedIterator<Item = &'static StationRecord> {
    let records = stations();
    let rows = storage.get_or_init(|| {
        let mut rows: Vec<_> = (0..u32::try_from(records.len()).unwrap()).collect();
        rows.sort_unstable_by_key(|&i| (key(&records[i as usize]), i));
        rows
    });
    let start = rows.partition_point(|&i| key(&records[i as usize]) < target);
    let len = rows[start..].partition_point(|&i| key(&records[i as usize]) == target);
    rows[start..start + len]
        .iter()
        .map(|&i| &records[i as usize])
}

pub fn station_by_cd(station_cd: i32) -> Option<&'static StationRecord> {
    static BY_CD: OnceLock<Vec<u32>> = OnceLock::new();
    station_rows(&BY_CD, |s| s.station_cd, station_cd).next_back()
}

pub fn stations_by_group(station_g_cd: i32) -> impl Iterator<Item = &'static StationRecord> {
    static BY_GROUP: OnceLock<Vec<u32>> = OnceLock::new();
    station_rows(&BY_GROUP, |s| s.station_g_cd, station_g_cd)
}

// ---------------------------------------------------------------- 路線

static LINES: OnceLock<Vec<Line>> = OnceLock::new();
static LINE_BY_CD: OnceLock<HashMap<i32, usize>> = OnceLock::new();

pub fn lines() -> &'static [Line] {
    LINES.get_or_init(build_lines)
}

pub fn line_by_cd(line_cd: i32) -> Option<&'static Line> {
    let idx = LINE_BY_CD.get_or_init(|| {
        lines()
            .iter()
            .enumerate()
            .map(|(i, l)| (l.line_cd, i))
            .collect()
    });
    idx.get(&line_cd).map(|&i| &lines()[i])
}

fn build_lines() -> Vec<Line> {
    let mut rdr = reader(LINES_CSV);
    let Ok(headers) = rdr.headers().cloned() else {
        return Vec::new();
    };
    let c = Cols::of(&headers);
    let Some(i_cd) = c.at("line_cd") else {
        panic!("lines の CSV に line_cd 列がありません");
    };
    for required in ["line_name", "line_name_k", "line_name_h"] {
        assert!(
            c.at(required).is_some(),
            "lines の CSV に {required} 列がありません"
        );
    }

    let i_company_cd = c.at("company_cd");
    let i_line_name = c.at("line_name");
    let i_line_name_k = c.at("line_name_k");
    let i_line_name_h = c.at("line_name_h");
    let i_line_name_r = c.at("line_name_r");
    let i_line_name_zh = c.at("line_name_zh");
    let i_line_name_ko = c.at("line_name_ko");
    let i_line_color_c = c.at("line_color_c");
    let i_line_type = c.at("line_type");
    let i_line_symbol1 = c.at("line_symbol1");
    let i_line_symbol2 = c.at("line_symbol2");
    let i_line_symbol3 = c.at("line_symbol3");
    let i_line_symbol4 = c.at("line_symbol4");
    let i_line_symbol1_color = c.at("line_symbol1_color");
    let i_line_symbol2_color = c.at("line_symbol2_color");
    let i_line_symbol3_color = c.at("line_symbol3_color");
    let i_line_symbol4_color = c.at("line_symbol4_color");
    let i_line_symbol1_shape = c.at("line_symbol1_shape");
    let i_line_symbol2_shape = c.at("line_symbol2_shape");
    let i_line_symbol3_shape = c.at("line_symbol3_shape");
    let i_line_symbol4_shape = c.at("line_symbol4_shape");
    let i_e_status = c.at("e_status");
    let i_e_sort = c.at("e_sort");
    let i_average_distance = c.at("average_distance");
    let i_transport_type = c.at("transport_type");

    let mut out = Vec::with_capacity(1024);
    for r in rdr.records().flatten() {
        let Some(line_cd) = opt_i32(&r, Some(i_cd)) else {
            continue;
        };
        out.push(Line {
            line_cd,
            company_cd: i32_or(&r, i_company_cd, 0),
            company: None,
            line_name: text(&r, i_line_name),
            line_name_k: text(&r, i_line_name_k),
            line_name_h: text(&r, i_line_name_h),
            // lines のこの 3 列は DB 側で既定値 `''` を持つ (line_name_r は NOT NULL)。
            // CSV は NULL と空文字を区別できないが、空になるのは値を入れない
            // バス路線だけで、そちらは既定値の `''` が入る。null にすると
            // 本番と食い違うので空文字として扱う。
            line_name_r: Some(text(&r, i_line_name_r)),
            line_name_zh: Some(text(&r, i_line_name_zh)),
            line_name_ko: Some(text(&r, i_line_name_ko)),
            line_color_c: opt_text(&r, i_line_color_c),
            line_type: opt_i32(&r, i_line_type),
            line_symbols: vec![],
            line_symbol1: opt_text(&r, i_line_symbol1),
            line_symbol2: opt_text(&r, i_line_symbol2),
            line_symbol3: opt_text(&r, i_line_symbol3),
            line_symbol4: opt_text(&r, i_line_symbol4),
            line_symbol1_color: opt_text(&r, i_line_symbol1_color),
            line_symbol2_color: opt_text(&r, i_line_symbol2_color),
            line_symbol3_color: opt_text(&r, i_line_symbol3_color),
            line_symbol4_color: opt_text(&r, i_line_symbol4_color),
            line_symbol1_shape: opt_text(&r, i_line_symbol1_shape),
            line_symbol2_shape: opt_text(&r, i_line_symbol2_shape),
            line_symbol3_shape: opt_text(&r, i_line_symbol3_shape),
            line_symbol4_shape: opt_text(&r, i_line_symbol4_shape),
            e_status: i32_or(&r, i_e_status, 0),
            e_sort: i32_or(&r, i_e_sort, 0),
            average_distance: opt_f64(&r, i_average_distance),
            station: None,
            train_type: None,
            line_group_cd: None,
            station_cd: None,
            station_g_cd: None,
            type_cd: None,
            transport_type: TransportType::from(i32_or(&r, i_transport_type, 0)),
        });
    }
    out
}

/// 路線が存在する駅だけを通す。lines に無い line_cd の駅は結果に出さない。
/// 座標検索がこの条件。
fn joins_line(record: &StationRecord) -> bool {
    line_by_cd(record.line_cd).is_some()
}

/// 名前検索は路線が有効であることも要求する。
/// これを見ないと廃止路線 (例: 成田エクスプレス, e_status=3) の駅が混ざる。
fn joins_active_line(record: &StationRecord) -> bool {
    line_by_cd(record.line_cd).is_some_and(|l| l.e_status == 0)
}

// ---------------------------------------------------------------- 事業者

static COMPANIES: OnceLock<Vec<Company>> = OnceLock::new();

pub fn companies() -> &'static [Company] {
    COMPANIES.get_or_init(build_companies)
}

fn build_companies() -> Vec<Company> {
    let mut rdr = reader(COMPANIES_CSV);
    let Ok(headers) = rdr.headers().cloned() else {
        return Vec::new();
    };
    let c = Cols::of(&headers);
    let Some(i_cd) = c.at("company_cd") else {
        panic!("companies の CSV に company_cd 列がありません");
    };
    for required in ["company_name", "company_name_k"] {
        assert!(
            c.at(required).is_some(),
            "companies の CSV に {required} 列がありません"
        );
    }

    let mut out = Vec::with_capacity(256);
    for r in rdr.records().flatten() {
        let Some(company_cd) = opt_i32(&r, Some(i_cd)) else {
            continue;
        };
        out.push(Company {
            company_cd,
            rr_cd: i32_or(&r, c.at("rr_cd"), 0),
            company_name: text(&r, c.at("company_name")),
            company_name_k: text(&r, c.at("company_name_k")),
            company_name_h: text(&r, c.at("company_name_h")),
            company_name_r: text(&r, c.at("company_name_r")),
            company_name_en: text(&r, c.at("company_name_en")),
            company_name_full_en: text(&r, c.at("company_name_full_en")),
            company_url: opt_text(&r, c.at("company_url")),
            company_type: i32_or(&r, c.at("company_type"), 0),
            e_status: i32_or(&r, c.at("e_status"), 0),
            e_sort: i32_or(&r, c.at("e_sort"), 0),
        });
    }
    out
}

// ---------------------------------------------------------------- 検索

/// 地球半径 (km)。距離計算と探索範囲の見積もりで同じ値を使う。
const EARTH_RADIUS_KM: f64 = 6371.0;

/// 球面距離 (km)。
///
/// 度単位のユークリッド距離だと緯度と経度を同じスケールで扱うことになり、
/// 東西方向を過大評価する。ここでは実距離で並べる。
pub fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_KM * a.sqrt().clamp(-1.0, 1.0).asin()
}

/// グリッド 1 マスの一辺 (度)。約 5.5km 四方。
/// 細かくするとマスの数 (= 索引の大きさ) が増え、粗くすると 1 マスあたりの
/// 走査件数が増える。近傍バス停の検索 (半径 300m) が 1 マスで収まる大きさ。
const GRID_CELL_DEG: f64 = 0.05;
/// マス数の上限。`offsets` は外接矩形に比例して確保するため、外れ値の座標が
/// 1 件混ざるだけで確保量が跳ね上がる。GTFS 由来のデータは外部入力なので、
/// 上限を超える場合はマスを粗くして収める (索引の役目は候補を絞ることなので、
/// 粗くしても返す結果は変わらない)。
const GRID_MAX_CELLS: usize = 1 << 22;
/// 最初に見る半径 (km)。市街地ならこの範囲で近傍バス停 50 件がそろう。
const INITIAL_SEARCH_RADIUS_KM: f64 = 1.0;
/// 半径の内側で件数が足りなかったときに広げる倍率。
const SEARCH_RADIUS_GROWTH: f64 = 4.0;

/// 索引に載せられる座標か。NaN・無限大や WGS84 の範囲外は、距離計算に使えない
/// うえに外接矩形だけを広げるので載せない。
fn indexable_coords(lat: f64, lon: f64) -> bool {
    lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0
}

fn cell_index(deg: f64, cell_deg: f64) -> i32 {
    (deg / cell_deg).floor() as i32
}

/// 駅を緯度経度のマスへ割り当てた索引。
///
/// 全件走査だと 1 回の近傍検索で駅の総数ぶん距離を計算することになる。
/// `trainRoute` は経路上の駅ごとに近傍バス停を引くため、経路が長いほど
/// (駅数 × 駅総数) で効いていた。マスに区切っておけば探索半径の内側だけで済む。
///
/// 添字は `stations()` のもの。CSR 形式で、`offsets[c]..offsets[c + 1]` が
/// マス c に属する駅の `items` 上の範囲を表す。
struct Grid {
    cell_deg: f64,
    min_i: i32,
    min_j: i32,
    rows: usize,
    cols: usize,
    offsets: Vec<u32>,
    items: Vec<u32>,
}

impl Grid {
    fn empty() -> Self {
        Grid {
            cell_deg: GRID_CELL_DEG,
            min_i: 0,
            min_j: 0,
            rows: 0,
            cols: 0,
            offsets: vec![0],
            items: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn build(want: i32) -> Self {
        let members: Vec<u32> = stations()
            .iter()
            .enumerate()
            .filter(|(_, s)| s.e_status == 0 && s.transport_type as i32 == want)
            .filter(|(_, s)| indexable_coords(s.lat, s.lon))
            .map(|(i, _)| i as u32)
            .collect();
        if members.is_empty() {
            return Grid::empty();
        }

        // 外接矩形がマス数の上限に収まるまでマスを粗くする。座標は WGS84 の
        // 範囲に収まっているので、この繰り返しは必ず終わる。
        let bounds = |cell_deg: f64| -> (i32, i32, usize, usize) {
            let (mut lo_i, mut hi_i) = (i32::MAX, i32::MIN);
            let (mut lo_j, mut hi_j) = (i32::MAX, i32::MIN);
            for &m in &members {
                let s = &stations()[m as usize];
                let (i, j) = (cell_index(s.lat, cell_deg), cell_index(s.lon, cell_deg));
                lo_i = lo_i.min(i);
                hi_i = hi_i.max(i);
                lo_j = lo_j.min(j);
                hi_j = hi_j.max(j);
            }
            (
                lo_i,
                lo_j,
                (hi_i - lo_i + 1) as usize,
                (hi_j - lo_j + 1) as usize,
            )
        };
        let mut cell_deg = GRID_CELL_DEG;
        let (mut min_i, mut min_j, mut rows, mut cols) = bounds(cell_deg);
        while rows.saturating_mul(cols) > GRID_MAX_CELLS {
            cell_deg *= 2.0;
            (min_i, min_j, rows, cols) = bounds(cell_deg);
        }

        // 度数分布 -> 累積和 -> 配置の 3 パスで CSR を組む
        let mut offsets = vec![0u32; rows * cols + 1];
        let cell_of = |s: &StationRecord| -> usize {
            let i = (cell_index(s.lat, cell_deg) - min_i) as usize;
            let j = (cell_index(s.lon, cell_deg) - min_j) as usize;
            i * cols + j
        };
        for &m in &members {
            offsets[cell_of(&stations()[m as usize]) + 1] += 1;
        }
        for c in 0..rows * cols {
            offsets[c + 1] += offsets[c];
        }
        let mut cursor = offsets.clone();
        let mut items = vec![0u32; members.len()];
        for &m in &members {
            let c = cell_of(&stations()[m as usize]);
            items[cursor[c] as usize] = m;
            cursor[c] += 1;
        }

        Grid {
            cell_deg,
            min_i,
            min_j,
            rows,
            cols,
            offsets,
            items,
        }
    }

    /// 半径 radius_km の円を必ず覆うマスの範囲 (両端を含む) を返す。
    ///
    /// 緯度差だけの距離は `EARTH_RADIUS_KM * Δφ` なので、そこから緯度の幅を出す。
    /// 経度差だけの距離は両端の緯度が高いほど短くなるため、探索帯のうち最も
    /// 極に近い緯度で見積もって幅を広めに取る。
    fn range(&self, lat: f64, lon: f64, radius_km: f64) -> (i32, i32, i32, i32) {
        let dlat_deg = (radius_km / EARTH_RADIUS_KM).to_degrees();
        let cos_phi = (lat.abs() + dlat_deg).min(90.0).to_radians().cos();
        let sin_half = radius_km / (2.0 * EARTH_RADIUS_KM * cos_phi);
        // cos_phi が 0 付近 (極) だと経度は絞れない。そのときは全周を見る。
        let dlon_deg = if cos_phi <= 0.0 || !sin_half.is_finite() || sin_half >= 1.0 {
            180.0
        } else {
            2.0 * sin_half.asin().to_degrees()
        };
        // 日付変更線をまたぐ範囲は 2 本の区間になる。分割して扱う価値がある
        // データ (日本) ではないので、その場合は経度を絞らず全周を見る。
        // 絞り込みを諦めるだけなので取りこぼしは起きない。
        let (j0, j1) = if dlon_deg >= 180.0 || lon - dlon_deg < -180.0 || lon + dlon_deg > 180.0 {
            (i32::MIN, i32::MAX)
        } else {
            (
                cell_index(lon - dlon_deg, self.cell_deg),
                cell_index(lon + dlon_deg, self.cell_deg),
            )
        };
        (
            cell_index(lat - dlat_deg, self.cell_deg),
            cell_index(lat + dlat_deg, self.cell_deg),
            j0,
            j1,
        )
    }

    /// この半径で索引の全域を覆うか。覆っていればこれ以上広げても増えない。
    fn covers_all(&self, lat: f64, lon: f64, radius_km: f64) -> bool {
        let (i0, i1, j0, j1) = self.range(lat, lon, radius_km);
        i0 <= self.min_i
            && i1 >= self.min_i + self.rows as i32 - 1
            && j0 <= self.min_j
            && j1 >= self.min_j + self.cols as i32 - 1
    }

    /// 半径 radius_km の円を覆うマスに属する駅を渡す。円の外の駅も混ざる。
    fn for_each_near(
        &self,
        lat: f64,
        lon: f64,
        radius_km: f64,
        mut f: impl FnMut(&'static StationRecord),
    ) {
        if self.is_empty() {
            return;
        }
        let (i0, i1, j0, j1) = self.range(lat, lon, radius_km);
        let i0 = i0.max(self.min_i);
        let i1 = i1.min(self.min_i + self.rows as i32 - 1);
        let j0 = j0.max(self.min_j);
        let j1 = j1.min(self.min_j + self.cols as i32 - 1);
        for i in i0..=i1 {
            let row = (i - self.min_i) as usize * self.cols;
            for j in j0..=j1 {
                let c = row + (j - self.min_j) as usize;
                for &m in &self.items[self.offsets[c] as usize..self.offsets[c + 1] as usize] {
                    f(&stations()[m as usize]);
                }
            }
        }
    }
}

/// 種別ごとのグリッド。TransportType は 0 = 鉄道 / 1 = バスの 2 値。
static RAIL_GRID: OnceLock<Grid> = OnceLock::new();
static BUS_GRID: OnceLock<Grid> = OnceLock::new();

fn grid_of(want: i32) -> &'static Grid {
    match want {
        w if w == TransportType::Bus as i32 => BUS_GRID.get_or_init(|| Grid::build(want)),
        w if w == TransportType::Rail as i32 => RAIL_GRID.get_or_init(|| Grid::build(want)),
        _ => EMPTY_GRID.get_or_init(Grid::empty),
    }
}

static EMPTY_GRID: OnceLock<Grid> = OnceLock::new();

/// 最近傍 limit 件を返す。路線を引けない駅は除く。
///
/// `want` は種別の絞り込み。指定した場合は距離の昇順。未指定 (RailAndBus) の
/// 場合は鉄道駅を先に、バス停を後に並べ、それぞれの中を距離の昇順にする
/// (`stationsNearby` の仕様)。件数の上限は混ぜた後の並びに掛かるので、鉄道駅が
/// limit 件そろえばバス停は返らない。移行前の SQL が `transport_type` を第 1 キー、
/// 距離を第 2 キーにしていたのと同じ並び。
pub fn nearest(
    lat: f64,
    lon: f64,
    limit: usize,
    want: Option<i32>,
) -> Vec<(&'static StationRecord, f64)> {
    // 索引に載せられない座標では探索を打ち切れない。lat が NaN だと
    // covers_all が永久に false のままで、半径を無限大まで広げ続けても
    // 抜けられない (リクエストが返らなくなる)。入口で弾く。
    if !indexable_coords(lat, lon) {
        return Vec::new();
    }
    let Some(want) = want else {
        // 鉄道駅が先に並ぶので、上限に届くまでの残り枠だけがバス停に回る。
        // 残り枠より遠いバス停は採用されないため、引くのも残り枠ぶんでよい。
        let mut out = nearest_of_type(lat, lon, limit, TransportType::Rail as i32);
        let rest = limit.saturating_sub(out.len());
        out.extend(nearest_of_type(lat, lon, rest, TransportType::Bus as i32));
        return out;
    };
    nearest_of_type(lat, lon, limit, want)
}

/// 距離の昇順、同着なら station_cd の昇順。
///
/// 同じ駅グループの駅は路線ごとに行が分かれるうえ座標を共有するため、距離だけで
/// 並べると同着が多数出る。以前は不安定ソートに任せていたので、どの路線の行が
/// 先に来るかがビルドごとに変わり得た。並びを決め切っておく。
fn by_distance_then_station_cd(
    a: &(&'static StationRecord, f64),
    b: &(&'static StationRecord, f64),
) -> std::cmp::Ordering {
    a.1.partial_cmp(&b.1)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.0.station_cd.cmp(&b.0.station_cd))
}

/// 半径 radius_km 以内の駅を距離の昇順で返す。件数の上限は掛けない。
///
/// 「上位 N 件」ではなく半径で切る用途 (駅の近傍バス停) 向け。最寄り N 件を
/// 作ってから半径で捨てると、採用されない駅の分まで組み立てることになる。
/// `nearest` と違い、路線を引けるかどうかは見ない (呼び出し側が
/// 路線で絞ってから件数を確定させるため)。
pub fn within_radius(
    lat: f64,
    lon: f64,
    radius_km: f64,
    want: i32,
) -> Vec<(&'static StationRecord, f64)> {
    let mut out: Vec<(&'static StationRecord, f64)> = Vec::new();
    // `nearest` と同じ理由で、索引に載せられない座標は入口で弾く
    if !radius_km.is_finite() || radius_km < 0.0 || !indexable_coords(lat, lon) {
        return out;
    }
    grid_of(want).for_each_near(lat, lon, radius_km, |record| {
        let distance = haversine_km(lat, lon, record.lat, record.lon);
        if distance <= radius_km {
            out.push((record, distance));
        }
    });
    out.sort_unstable_by(by_distance_then_station_cd);
    out
}

/// 指定した種別の駅から最近傍 limit 件を距離昇順で返す。
///
/// 半径 r の範囲に limit 件そろえば、r より外に上位 limit 件は存在しない。
/// そこでグリッド索引で半径 r の内側だけを見て、足りなければ r を広げる。
/// 索引の外接矩形を覆っても足りなければ、その種別の全件がそろっている。
fn nearest_of_type(
    lat: f64,
    lon: f64,
    limit: usize,
    want: i32,
) -> Vec<(&'static StationRecord, f64)> {
    if limit == 0 {
        return Vec::new();
    }
    let grid = grid_of(want);
    if grid.is_empty() {
        return Vec::new();
    }

    let mut radius_km = INITIAL_SEARCH_RADIUS_KM;
    loop {
        let covers_all = grid.covers_all(lat, lon, radius_km);
        let mut scored: Vec<(&'static StationRecord, f64)> = Vec::new();
        let mut within = 0usize;
        grid.for_each_near(lat, lon, radius_km, |record| {
            if !joins_line(record) {
                return;
            }
            let distance = haversine_km(lat, lon, record.lat, record.lon);
            if distance <= radius_km {
                within += 1;
            }
            scored.push((record, distance));
        });

        // 半径の内側で limit 件そろっていれば、外側を見る必要はない。
        // 覆い切った場合はそれ以上広げても増えないので打ち切る。
        if within >= limit || covers_all {
            if limit < scored.len() {
                scored.select_nth_unstable_by(limit, by_distance_then_station_cd);
                scored.truncate(limit);
            }
            scored.sort_unstable_by(by_distance_then_station_cd);
            return scored;
        }
        radius_km *= SEARCH_RADIUS_GROWTH;
    }
}

/// 駅名・読み・ローマ字・中国語・韓国語のいずれかへの部分一致で引く。
/// 正規化には domain 層の `normalize_for_search` を使う。
///
/// 件数の絞り込みは呼び出し側で行う。出発駅による絞り込みの後に件数を切る
/// 必要があるため、ここで切ると結果が変わる。
pub fn search_by_name(query: &str, want: Option<i32>) -> Vec<&'static StationRecord> {
    if query.is_empty() {
        return Vec::new();
    }
    // s.station_name_k LIKE $4 用: ひらがな→カタカナ、全角→半角
    let katakana = normalize_for_search(query);
    // s.station_name_rn ILIKE $3 用
    let lowered = query.to_lowercase();

    let mut hits: Vec<(&'static StationRecord, u8)> = stations()
        .iter()
        .filter(|s| s.e_status == 0)
        .filter(|s| joins_active_line(s))
        .filter(|s| want.is_none_or(|w| s.transport_type as i32 == w))
        .filter_map(|s| {
            let [reading, _, roman_lower, chinese, korean] = s.names();
            let rank = [
                name_match_rank(s.name(), query),
                roman_lower
                    .optional()
                    .and_then(|v| name_match_rank(v, &lowered)),
                name_match_rank(reading.as_str(), &katakana),
                chinese.optional().and_then(|v| name_match_rank(v, query)),
                korean.optional().and_then(|v| name_match_rank(v, query)),
            ]
            .into_iter()
            .flatten()
            .min()?;
            Some((s, rank))
        })
        .collect();

    // 一致度を一度だけ計算し、取得上限を掛ける前に完全一致を先頭にする。
    hits.sort_unstable_by(|(a, a_rank), (b, b_rank)| {
        a_rank
            .cmp(b_rank)
            .then_with(|| a.station_g_cd.cmp(&b.station_g_cd))
            .then_with(|| a.name().cmp(b.name()))
            .then_with(|| a.station_cd.cmp(&b.station_cd))
    });
    hits.into_iter().map(|(station, _)| station).collect()
}

/// 完全一致、前方一致、部分一致の順。検索対象と正規化は従来どおり。
fn name_match_rank(name: &str, query: &str) -> Option<u8> {
    if name == query {
        Some(0)
    } else if name.starts_with(query) {
        Some(1)
    } else if name.contains(query) {
        Some(2)
    } else {
        None
    }
}

// ---------------------------------------------------------------- 列車種別

const TYPES_CSV: &str = include_str!(concat!(env!("OUT_DIR"), "/types.csv"));
/// build.rs が生成した固定長バイナリ (1 行 = i32 x 4, リトルエンディアン)。
/// CSV のままだと 41,250 行のパースがコールドスタートの大半を占めるため。
const SST_BIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sst.bin"));
/// build.rs 側と揃えた欠損値表現
const NULL_I32: i32 = i32::MIN;

/// types.csv の 1 行。`id` は行順に 1 始まりで振る
/// (`TrainType.typeId` として応答に出る)。
pub struct TypeRecord {
    pub id: i32,
    pub type_cd: i32,
    pub type_name: String,
    pub type_name_k: String,
    pub type_name_r: Option<String>,
    pub type_name_zh: Option<String>,
    pub type_name_ko: Option<String>,
    pub color: String,
    pub direction: Option<i32>,
    pub kind: Option<i32>,
    /// 系統の優先度。大きいものを優先する。
    pub priority: i32,
}

/// station_station_types.csv の 1 行。
///
/// `id` は停車順序そのものとして使われるため、取り込み順に 1 始まりの
/// 連番を振る。
pub struct SstRecord {
    pub id: i32,
    pub station_cd: i32,
    pub type_cd: i32,
    pub line_group_cd: Option<i32>,
    pub pass: Option<i32>,
}

static TYPES: OnceLock<Vec<TypeRecord>> = OnceLock::new();
static TYPE_BY_CD: OnceLock<HashMap<i32, usize>> = OnceLock::new();
const SST_BY_STATION: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sst.station.idx"));
const SST_BY_GROUP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sst.group.idx"));

pub fn types() -> &'static [TypeRecord] {
    TYPES.get_or_init(build_types)
}

pub fn type_by_cd(type_cd: i32) -> Option<&'static TypeRecord> {
    let idx = TYPE_BY_CD.get_or_init(|| {
        types()
            .iter()
            .enumerate()
            .map(|(i, t)| (t.type_cd, i))
            .collect()
    });
    idx.get(&type_cd).map(|&i| &types()[i])
}

fn build_types() -> Vec<TypeRecord> {
    let mut rdr = reader(TYPES_CSV);
    let Ok(headers) = rdr.headers().cloned() else {
        return Vec::new();
    };
    let c = Cols::of(&headers);
    let Some(i_cd) = c.at("type_cd") else {
        return Vec::new();
    };

    // 生成物の id は全行に連番で振られている。こちらで行をスキップすると
    // ずれるが、この id は station.type_id として応答に出るため、
    // ずれていたら索引構築を中断する。
    let i_id = c.at("id");
    let mut out = Vec::with_capacity(512);
    let mut serial = 0i32;
    for r in rdr.records().flatten() {
        let Some(type_cd) = opt_i32(&r, Some(i_cd)) else {
            continue;
        };
        serial += 1;
        if let Some(actual) = opt_i32(&r, i_id) {
            assert_eq!(
                actual, serial,
                "types.csv の id が連番ではない (期待 {serial}, 実際 {actual})"
            );
        }
        out.push(TypeRecord {
            id: serial,
            type_cd,
            type_name: text(&r, c.at("type_name")),
            type_name_k: text(&r, c.at("type_name_k")),
            type_name_r: opt_text(&r, c.at("type_name_r")),
            type_name_zh: opt_text(&r, c.at("type_name_zh")),
            type_name_ko: opt_text(&r, c.at("type_name_ko")),
            color: text(&r, c.at("color")),
            direction: opt_i32(&r, c.at("direction")),
            kind: opt_i32(&r, c.at("kind")),
            priority: i32_or(&r, c.at("priority"), 0),
        });
    }
    out
}

fn sst_record(row: u32) -> SstRecord {
    let fields = SST_BIN.as_chunks::<16>().0[row as usize].as_chunks::<4>().0;
    let value = |i: usize| i32::from_le_bytes(fields[i]);
    let nullable = |v| (v != NULL_I32).then_some(v);
    SstRecord {
        id: row as i32 + 1,
        station_cd: value(0),
        type_cd: value(1),
        line_group_cd: nullable(value(2)),
        pass: nullable(value(3)),
    }
}

/// Binary search the build-time row index, keeping the original order within each key.
fn sst_lookup(index: &'static [u8], column: usize, target: i32) -> impl Iterator<Item = SstRecord> {
    let rows = index.as_chunks::<4>().0;
    let key = |row: &[u8; 4]| {
        let offset = u32::from_le_bytes(*row) as usize * 16 + column * 4;
        i32::from_le_bytes(SST_BIN[offset..offset + 4].try_into().unwrap())
    };
    let start = rows.partition_point(|r| key(r) < target);
    let len = rows[start..].partition_point(|r| key(r) == target);
    rows[start..start + len]
        .iter()
        .map(|r| sst_record(u32::from_le_bytes(*r)))
}

pub fn sst_by_station(station_cd: i32) -> impl Iterator<Item = SstRecord> {
    sst_lookup(SST_BY_STATION, 0, station_cd)
}

pub fn first_line_group_cd(station_cd: i32) -> Option<i32> {
    sst_by_station(station_cd).find_map(|s| s.line_group_cd)
}

pub fn line_group_cds() -> Vec<i32> {
    let mut groups = Vec::new();
    for row in SST_BY_GROUP.as_chunks::<4>().0 {
        let offset = u32::from_le_bytes(*row) as usize * 16 + 8;
        let group = i32::from_le_bytes(SST_BIN[offset..offset + 4].try_into().unwrap());
        if groups.last() != Some(&group) {
            groups.push(group);
        }
    }
    groups
}

pub fn sst_by_group(line_group_cd: i32) -> impl Iterator<Item = SstRecord> {
    sst_lookup(SST_BY_GROUP, 2, line_group_cd)
}

// ---------------------------------------------------------------- 線路の長さ

/// build.rs が生成した固定長バイナリ (1 行 = i32 x 3, リトルエンディアン)。
/// (station_cd1, station_cd2, 線路の長さ (整数メートル)) で、station_cd1 < station_cd2 の
/// 組の昇順に並んでいる。
const CONNECTIONS_BIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/connections.bin"));

/// 2 駅のあいだの線路の長さ (メートル)。組は向きを問わない。
///
/// preprocessor が求めたのは、API が返す駅の並びで隣り合う組だけ。それ以外の組と、
/// 線路のデータが無い組は `None`。
///
/// 並べ済みのバイナリを二分探索するので、索引を作る必要が無い
/// (コールドスタートの費用が掛からない)。
pub fn track_distance(a: i32, b: i32) -> Option<f64> {
    let rows = CONNECTIONS_BIN.as_chunks::<12>().0;
    let read = |row: &[u8; 12], i: usize| -> i32 {
        i32::from_le_bytes([row[i * 4], row[i * 4 + 1], row[i * 4 + 2], row[i * 4 + 3]])
    };
    let key = (a.min(b), a.max(b));
    rows.binary_search_by(|row| (read(row, 0), read(row, 1)).cmp(&key))
        .ok()
        .map(|i| read(&rows[i], 2) as f64)
}

/// line_cd -> line_name_rn。
/// Line エンティティは line_name_rn を持たない (検索専用列) ため別に保持する。
static LINE_NAME_RN: OnceLock<HashMap<i32, String>> = OnceLock::new();

pub fn line_name_rn(line_cd: i32) -> Option<&'static str> {
    LINE_NAME_RN
        .get_or_init(|| {
            let mut rdr = reader(LINES_CSV);
            let Ok(headers) = rdr.headers().cloned() else {
                return HashMap::new();
            };
            let c = Cols::of(&headers);
            let (Some(i_cd), Some(i_rn)) = (c.at("line_cd"), c.at("line_name_rn")) else {
                return HashMap::new();
            };
            let mut map = HashMap::with_capacity(1024);
            for r in rdr.records().flatten() {
                let (Some(cd), Some(rn)) = (opt_i32(&r, Some(i_cd)), opt_text(&r, Some(i_rn)))
                else {
                    continue;
                };
                map.insert(cd, rn);
            }
            map
        })
        .get(&line_cd)
        .map(String::as_str)
}

pub fn stations_by_line(line_cd: i32) -> impl Iterator<Item = &'static StationRecord> {
    static BY_LINE: OnceLock<Vec<u32>> = OnceLock::new();
    station_rows(&BY_LINE, |s| s.line_cd, line_cd)
}

// ---------------------------------------------------------------- 路線名の別名

const ALIASES_CSV: &str = include_str!(concat!(env!("OUT_DIR"), "/aliases.csv"));
const LINE_ALIASES_CSV: &str = include_str!(concat!(env!("OUT_DIR"), "/line_aliases.csv"));

/// aliases.csv の 1 行。路線名を差し替えるための別名。
/// 例: 東武伊勢崎線 -> 東武スカイツリーライン
pub struct AliasRecord {
    pub line_name: Option<String>,
    pub line_name_k: Option<String>,
    pub line_name_h: Option<String>,
    pub line_name_r: Option<String>,
    pub line_name_zh: Option<String>,
    pub line_name_ko: Option<String>,
    pub line_color_c: Option<String>,
}

/// station_cd -> 別名。
///
/// 別名は駅ごとに引く。
/// で路線名 7 列を差し替える。
static ALIAS_BY_STATION: OnceLock<HashMap<i32, AliasRecord>> = OnceLock::new();

pub fn alias_by_station(station_cd: i32) -> Option<&'static AliasRecord> {
    ALIAS_BY_STATION
        .get_or_init(build_alias_index)
        .get(&station_cd)
}

fn build_alias_index() -> HashMap<i32, AliasRecord> {
    // まず alias 本体を id で引けるようにする
    let mut by_id: HashMap<i32, AliasRecord> = HashMap::new();
    {
        let mut rdr = reader(ALIASES_CSV);
        let Ok(headers) = rdr.headers().cloned() else {
            return HashMap::new();
        };
        let c = Cols::of(&headers);
        let Some(i_id) = c.at("id") else {
            panic!("aliases の CSV に id 列がありません");
        };
        for r in rdr.records().flatten() {
            let Some(id) = opt_i32(&r, Some(i_id)) else {
                continue;
            };
            by_id.insert(
                id,
                AliasRecord {
                    line_name: opt_text(&r, c.at("line_name")),
                    line_name_k: opt_text(&r, c.at("line_name_k")),
                    line_name_h: opt_text(&r, c.at("line_name_h")),
                    line_name_r: opt_text(&r, c.at("line_name_r")),
                    line_name_zh: opt_text(&r, c.at("line_name_zh")),
                    line_name_ko: opt_text(&r, c.at("line_name_ko")),
                    line_color_c: opt_text(&r, c.at("line_color_c")),
                },
            );
        }
    }

    // 駅ごとの紐付けを引く
    let mut out: HashMap<i32, AliasRecord> = HashMap::new();
    let mut rdr = reader(LINE_ALIASES_CSV);
    let Ok(headers) = rdr.headers().cloned() else {
        return out;
    };
    let c = Cols::of(&headers);
    let (Some(i_station), Some(i_alias)) = (c.at("station_cd"), c.at("alias_cd")) else {
        panic!("line_aliases の CSV に station_cd / alias_cd が必要です");
    };
    for r in rdr.records().flatten() {
        let (Some(station_cd), Some(alias_cd)) =
            (opt_i32(&r, Some(i_station)), opt_i32(&r, Some(i_alias)))
        else {
            continue;
        };
        if let Some(alias) = by_id.get(&alias_cd) {
            out.insert(
                station_cd,
                AliasRecord {
                    line_name: alias.line_name.clone(),
                    line_name_k: alias.line_name_k.clone(),
                    line_name_h: alias.line_name_h.clone(),
                    line_name_r: alias.line_name_r.clone(),
                    line_name_zh: alias.line_name_zh.clone(),
                    line_name_ko: alias.line_name_ko.clone(),
                    line_color_c: alias.line_color_c.clone(),
                },
            );
        }
    }
    out
}

/// 駅に紐づく別名を Line へ反映する。
///
/// 別名があれば路線名 7 列を差し替える。Line 単体で引く API
/// (find_by_id / get_by_ids) は別名を見ないので、駅を伴う経路でのみ適用する。
pub fn apply_line_alias(line: &mut Line, station_cd: i32) {
    let Some(alias) = alias_by_station(station_cd) else {
        return;
    };
    let pick = |a: Option<&String>, current: Option<String>| -> Option<String> {
        a.cloned().filter(|v| !v.is_empty()).or(current)
    };
    if let Some(v) = pick(alias.line_name.as_ref(), Some(line.line_name.clone())) {
        line.line_name = v;
    }
    if let Some(v) = pick(alias.line_name_k.as_ref(), Some(line.line_name_k.clone())) {
        line.line_name_k = v;
    }
    if let Some(v) = pick(alias.line_name_h.as_ref(), Some(line.line_name_h.clone())) {
        line.line_name_h = v;
    }
    line.line_name_r = pick(alias.line_name_r.as_ref(), line.line_name_r.clone());
    line.line_name_zh = pick(alias.line_name_zh.as_ref(), line.line_name_zh.clone());
    line.line_name_ko = pick(alias.line_name_ko.as_ref(), line.line_name_ko.clone());
    line.line_color_c = pick(alias.line_color_c.as_ref(), line.line_color_c.clone());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_index_reserves_only_a_pointer_per_line_for_the_optional_station() {
        let indexed = lines();
        assert!(indexed.iter().all(|line| line.station.is_none()));
        assert_eq!(
            std::mem::size_of_val(&indexed[0].station),
            std::mem::size_of::<&Station>()
        );
    }

    #[test]
    fn name_search_keeps_hara_exact_matches_before_partial_matches() {
        let hits = search_by_name("原", Some(TransportType::Rail as i32));
        let exact_count = hits.iter().take_while(|s| s.name() == "原").count();
        assert!(exact_count > 0);
        assert!(hits[..exact_count].iter().any(|s| s.line_cd == 99516));
        assert!(hits[exact_count..].iter().any(|s| s.name() == "秋葉原"));
        let prefix_end = hits
            .iter()
            .take_while(|s| s.name().starts_with("原"))
            .count();
        assert!(prefix_end > exact_count);
        assert!(hits[prefix_end..]
            .iter()
            .all(|s| !s.name().starts_with("原")));
    }

    #[test]
    fn name_search_ranks_normalized_readings_and_roman_names() {
        for query in ["はら", "ハラ", "HARA"] {
            let hits = search_by_name(query, Some(TransportType::Rail as i32));
            assert!(!hits.is_empty(), "query={query}");
            assert_eq!(hits[0].name(), "原", "query={query}");
        }
        assert!(search_by_name("", None).is_empty());
        assert_eq!(name_match_rank("原", "原"), Some(0));
        assert_eq!(name_match_rank("原宿", "原"), Some(1));
        assert_eq!(name_match_rank("秋葉原", "原"), Some(2));
        assert_eq!(name_match_rank("東京", "原"), None);
    }

    /// グリッド索引の正解となる全件走査。索引を入れる前の実装そのもの。
    fn nearest_by_full_scan(
        lat: f64,
        lon: f64,
        limit: usize,
        want: Option<i32>,
    ) -> Vec<(&'static StationRecord, f64)> {
        let mut scored: Vec<(&StationRecord, f64)> = stations()
            .iter()
            .filter(|s| s.e_status == 0)
            .filter(|s| joins_line(s))
            .filter(|s| want.is_none_or(|w| s.transport_type as i32 == w))
            .map(|s| (s, haversine_km(lat, lon, s.lat, s.lon)))
            .collect();

        // 種別を指定しない場合は鉄道が先、バスが後。その中では距離順
        // (`stationsNearby` の仕様)。種別を指定した場合は第 1 キーが定数に
        // なるので、同じ比較関数で距離順になる。
        let cmp = |a: &(&'static StationRecord, f64), b: &(&'static StationRecord, f64)| {
            (a.0.transport_type as i32)
                .cmp(&(b.0.transport_type as i32))
                .then_with(|| by_distance_then_station_cd(a, b))
        };
        if limit < scored.len() {
            scored.select_nth_unstable_by(limit, cmp);
            scored.truncate(limit);
        }
        scored.sort_unstable_by(cmp);
        scored
    }

    fn assert_same_as_full_scan(lat: f64, lon: f64, limit: usize, want: Option<i32>) {
        let expected = nearest_by_full_scan(lat, lon, limit, want);
        let actual = nearest(lat, lon, limit, want);
        assert_eq!(
            expected.len(),
            actual.len(),
            "件数が違う ({lat}, {lon}) want={want:?} limit={limit}"
        );
        for (i, (e, a)) in expected.iter().zip(actual.iter()).enumerate() {
            // 種別・距離・station_cd の 3 キーで並びが決まり切るので、駅まで一致する
            assert!(
                e.0.station_cd == a.0.station_cd
                    && e.0.transport_type == a.0.transport_type
                    && (e.1 - a.1).abs() < 1e-9,
                "{i} 件目が違う ({lat}, {lon}) want={want:?} limit={limit}: \
                 期待 {} {:?} {} 実際 {} {:?} {}",
                e.0.station_cd,
                e.0.transport_type,
                e.1,
                a.0.station_cd,
                a.0.transport_type,
                a.1
            );
        }
    }

    /// 線路の長さのバイナリは (小さい駅, 大きい駅) の昇順で重複が無く、
    /// どちらの向きで引いても同じ値になる。並びが崩れると二分探索が取りこぼす。
    #[test]
    fn track_distances_are_sorted_and_symmetric() {
        let rows = CONNECTIONS_BIN.as_chunks::<12>();
        assert!(
            rows.1.is_empty(),
            "connections.bin が 12 バイトの倍数ではない"
        );
        let read = |row: &[u8; 12], i: usize| {
            i32::from_le_bytes(row[i * 4..i * 4 + 4].try_into().unwrap())
        };
        let keys: Vec<(i32, i32)> = rows.0.iter().map(|r| (read(r, 0), read(r, 1))).collect();
        assert!(keys.iter().all(|(a, b)| a < b));
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        for row in rows.0 {
            let (a, b, distance) = (read(row, 0), read(row, 1), read(row, 2) as f64);
            assert_eq!(track_distance(a, b), Some(distance));
            assert_eq!(track_distance(b, a), Some(distance));
        }
        assert_eq!(track_distance(-1, -2), None);
    }

    /// グリッド索引は全件走査と同じ結果を返す。
    /// 索引の絞り込みが範囲を取りこぼすと最近傍が欠けるため、実データで突き合わせる。
    #[test]
    fn grid_search_matches_full_scan() {
        // 実在の駅の座標を、データの大きさによらず 40 点ほど抜き出す
        let step = (stations().len() / 40).max(1);
        let sampled = stations().iter().step_by(step).map(|s| (s.lat, s.lon));
        // 駅から離れた座標 (海上・国外)、および索引の外側
        let outside = [
            (35.0, 145.0),
            (43.5, 141.0),
            (26.2, 127.7),
            (0.0, 0.0),
            (51.5, -0.1),
            (-33.9, 151.2),
        ];
        for (lat, lon) in sampled.chain(outside) {
            for want in [None, Some(0), Some(1)] {
                for limit in [1usize, 50] {
                    assert_same_as_full_scan(lat, lon, limit, want);
                }
            }
        }
    }

    /// 極や日付変更線の付近でも打ち切れること。
    /// 経度の絞り込みが日付変更線をまたぐ場合、範囲が索引を覆えず
    /// 半径を広げ続ける (無限ループになる) 経路があった。
    #[test]
    fn grid_search_terminates_at_the_poles_and_the_antimeridian() {
        for (lat, lon) in [
            (89.9, 179.9),
            (-89.9, -179.9),
            (89.9, -179.9),
            (-89.9, 179.9),
            (35.0, 179.99),
            (35.0, -179.99),
            (90.0, 0.0),
            (-90.0, 0.0),
        ] {
            for want in [None, Some(0), Some(1)] {
                assert_same_as_full_scan(lat, lon, 5, want);
            }
        }
    }

    /// 半径 0 件要求と、存在しない種別を渡した場合。
    #[test]
    fn grid_search_handles_degenerate_requests() {
        assert!(nearest(35.681382, 139.766084, 0, None).is_empty());
        assert!(nearest(35.681382, 139.766084, 5, Some(99)).is_empty());
    }

    /// `within_radius` は半径以内の駅を距離の昇順で漏れなく返す。
    /// 近傍バス停の採否をそのまま決めるので、全件走査と突き合わせる。
    #[test]
    fn within_radius_matches_full_scan() {
        let rail = TransportType::Rail as i32;
        let step = (stations().len() / 30).max(1);
        for record in stations().iter().step_by(step) {
            for radius_km in [0.0, 0.3, 2.0, 25.0] {
                let mut expected: Vec<(i32, f64)> = stations()
                    .iter()
                    .filter(|s| s.e_status == 0 && s.transport_type as i32 == rail)
                    .map(|s| {
                        (
                            s.station_cd,
                            haversine_km(record.lat, record.lon, s.lat, s.lon),
                        )
                    })
                    .filter(|(_, d)| *d <= radius_km)
                    .collect();
                expected.sort_by(|a, b| {
                    a.1.partial_cmp(&b.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.0.cmp(&b.0))
                });
                let actual: Vec<(i32, f64)> =
                    within_radius(record.lat, record.lon, radius_km, rail)
                        .into_iter()
                        .map(|(s, d)| (s.station_cd, d))
                        .collect();
                assert_eq!(
                    expected, actual,
                    "({}, {}) radius={radius_km}km",
                    record.lat, record.lon
                );
            }
        }
    }

    /// 半径ちょうどの駅を含み、負の半径は空を返す。
    #[test]
    fn within_radius_handles_the_boundary_and_negative_radius() {
        let rail = TransportType::Rail as i32;
        let origin = &stations()[0];
        // 自分自身は距離 0 なので、半径 0 でも含まれる
        let at_zero = within_radius(origin.lat, origin.lon, 0.0, rail);
        assert!(
            at_zero
                .iter()
                .any(|(s, _)| s.station_cd == origin.station_cd),
            "半径 0 で距離 0 の駅が落ちている"
        );
        assert!(at_zero.iter().all(|(_, d)| *d == 0.0));

        // 2 番目に近い駅の距離を半径にすると、その駅は含まれる (境界を含む)
        let near = within_radius(origin.lat, origin.lon, 50.0, rail);
        if let Some((boundary, distance)) = near.last().map(|(s, d)| (s.station_cd, *d)) {
            let exact = within_radius(origin.lat, origin.lon, distance, rail);
            assert!(
                exact.iter().any(|(s, _)| s.station_cd == boundary),
                "半径ちょうどの駅が落ちている"
            );
        }

        assert!(within_radius(origin.lat, origin.lon, -1.0, rail).is_empty());
    }

    /// 索引に載せられない座標を渡しても打ち切れること。
    ///
    /// lat が NaN だと covers_all が永久に false のままで、半径を無限大まで
    /// 広げ続けても抜けられない。入口で弾いていないとこのテストは終わらない。
    #[test]
    fn nearest_rejects_coordinates_it_cannot_index() {
        for (lat, lon) in [
            (f64::NAN, 139.766084),
            (35.681382, f64::NAN),
            (f64::INFINITY, 139.766084),
            (35.681382, f64::NEG_INFINITY),
            (90.1, 139.766084),
            (35.681382, 180.1),
        ] {
            for want in [None, Some(TransportType::Rail as i32)] {
                assert!(
                    nearest(lat, lon, 5, want).is_empty(),
                    "({lat}, {lon}) want={want:?} が空でない"
                );
            }
            assert!(within_radius(lat, lon, 1.0, TransportType::Rail as i32).is_empty());
        }
    }

    /// 索引に載せられない座標を弾く。NaN や範囲外が混ざると外接矩形だけが
    /// 広がり、マスの確保量が跳ね上がる。
    #[test]
    fn indexable_coords_rejects_invalid_values() {
        assert!(indexable_coords(35.681382, 139.766084));
        assert!(indexable_coords(-90.0, 180.0));
        assert!(!indexable_coords(f64::NAN, 139.0));
        assert!(!indexable_coords(35.0, f64::INFINITY));
        assert!(!indexable_coords(90.1, 139.0));
        assert!(!indexable_coords(35.0, 180.1));
    }

    /// 実データのグリッドがマス数の上限に収まっている。
    #[test]
    fn grid_stays_within_the_cell_cap() {
        for want in [TransportType::Rail as i32, TransportType::Bus as i32] {
            let grid = grid_of(want);
            assert!(
                grid.rows * grid.cols <= GRID_MAX_CELLS,
                "種別 {want} のマス数 {} が上限を超えている",
                grid.rows * grid.cols
            );
        }
    }

    /// 索引が返す距離は haversine_km と一致し、距離の昇順に並ぶ。
    #[test]
    fn grid_search_returns_sorted_distances() {
        let hits = nearest(35.681382, 139.766084, 20, Some(TransportType::Rail as i32));
        assert!(!hits.is_empty());
        for pair in hits.windows(2) {
            assert!(pair[0].1 <= pair[1].1, "距離の昇順になっていない");
        }
        for (record, distance) in &hits {
            let expected = haversine_km(35.681382, 139.766084, record.lat, record.lon);
            assert!((expected - distance).abs() < 1e-9);
        }
    }

    /// `stationsNearby` の並びは鉄道駅が先、バス停が後。種別を指定しない場合も
    /// 種別で分かれ、距離の昇順はそれぞれの中だけで成り立つ。
    #[test]
    fn nearest_puts_rail_before_bus() {
        let step = (stations().len() / 40).max(1);
        for record in stations().iter().step_by(step) {
            for limit in [5usize, 50] {
                let hits = nearest(record.lat, record.lon, limit, None);
                for pair in hits.windows(2) {
                    let (former, latter) = (pair[0].0.transport_type, pair[1].0.transport_type);
                    assert!(
                        (former as i32) <= (latter as i32),
                        "({}, {}) limit={limit}: バス停が鉄道駅より先に来ている \
                         ({former:?} -> {latter:?})",
                        record.lat,
                        record.lon,
                    );
                    if former as i32 == latter as i32 {
                        assert!(
                            pair[0].1 <= pair[1].1,
                            "({}, {}) limit={limit}: 種別 {former:?} の中が距離の昇順に \
                             なっていない ({} -> {})",
                            record.lat,
                            record.lon,
                            pair[0].1,
                            pair[1].1
                        );
                    }
                }
            }
        }
    }

    /// 鉄道駅だけで上限に届く地点では、どれだけ近くてもバス停は返らない。
    /// 上限は種別ごとではなく、混ぜた後の並びに掛かる。
    #[test]
    fn nearest_fills_the_limit_with_rail_before_bus() {
        // 東京駅前。周囲にはバス停も鉄道駅も多数ある
        let (lat, lon) = (35.681382, 139.766084);
        let rail = nearest(lat, lon, 5, Some(TransportType::Rail as i32));
        assert_eq!(rail.len(), 5, "鉄道駅が 5 件そろう地点で測る");
        // DISABLE_BUS_FEATURE で組んだ鉄道のみのデータでは確かめようがない
        if nearest(lat, lon, 5, Some(TransportType::Bus as i32)).is_empty() {
            return;
        }

        let hits = nearest(lat, lon, 5, None);
        // all() は空でも通るので、上限まで埋まっていることを先に確かめる
        assert_eq!(hits.len(), 5, "鉄道駅で上限が埋まる地点で 5 件返らない");
        assert!(
            hits.iter()
                .all(|(record, _)| record.transport_type == TransportType::Rail),
            "鉄道駅で上限が埋まる地点にバス停が混ざっている"
        );
    }
}
