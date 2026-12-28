use core::panic;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use csv::{ReaderBuilder, StringRecord};
use stationapi::domain::service_rules::{lookup_service_rule, parse_service_rules, ServiceRuleMap};

/// `2!lines.csv` の列インデックス。
const LINES_COL_LINE_CD: usize = 0;
const LINES_COL_E_STATUS: usize = 23;

/// `3!stations.csv` の列インデックス。
const STATIONS_COL_STATION_CD: usize = 0;
const STATIONS_COL_STATION_G_CD: usize = 1;
const STATIONS_COL_LINE_CD: usize = 13;
const STATIONS_COL_LON: usize = 17;
const STATIONS_COL_LAT: usize = 18;
const STATIONS_COL_E_STATUS: usize = 21;
const STATIONS_COL_E_SORT: usize = 22;

/// 並び順(`ORDER BY e_sort, station_cd`)が崩れると API の経路スライスから
/// 駅が欠落する箇所の期待並び。`(line_cd, 連続して並ぶべき station_cd 列)`。
///
/// 都営大江戸線は都庁前が環状部始端(9930100)と放射部接続側(9930101)の
/// 2レコードで表現される「6の字」路線で、放射部側の都庁前が
/// 「…→新宿→都庁前→西新宿五丁目→…」の位置から外れると、新宿⇔放射部を
/// 跨ぐ区間の到着推定から都庁前が丸ごと欠落し、ETAが一駅分短くなる
/// (#1589 で e_sort 重複時の station_cd タイブレークが反転して発生、
/// #1595 で修正)。この退行を CI で検知する。
const EXPECTED_CONSECUTIVE_STATION_ORDERS: &[(u32, &[u32])] = &[
    // 都営大江戸線: 環状部始端の都庁前の直後は新宿西口。
    (99301, &[9930100, 9930102]),
    // 都営大江戸線: 新宿 → 都庁前(放射部側) → 西新宿五丁目。
    (99301, &[9930128, 9930101, 9930129]),
    // #1655: 箱根の信号場と駅前大橋ルート。
    (
        99339,
        &[9933906, 9933912, 9933907, 9933913, 9933914, 9933908],
    ),
    (99710, &[9971001, 9971004, 9971005]),
    (99711, &[9971101, 9971104, 9971105]),
    (99713, &[9971301, 9971319, 9971320, 9971305]),
    (99714, &[9971401, 9971404, 9971405]),
    (99719, &[9971901, 9971902]),
    (99719, &[9971913, 9971914, 9971915, 9971916]),
    (99719, &[9971921, 9971922]),
];

/// 正規CSVの参照・駅順・運行規則を検証し、不正時はレポートを出力して失敗する。
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut invalid_station_ids: Vec<String> = Vec::new();
    let mut invalid_type_ids: Vec<String> = Vec::new();
    let mut invalid_line_ids: Vec<String> = Vec::new();

    let data_path: &Path = Path::new("data");
    let mut rdr = ReaderBuilder::new().from_path(data_path.join("3!stations.csv"))?;
    let station_records: Vec<StringRecord> = rdr.records().collect::<Result<Vec<_>, _>>()?;
    let station_ids: HashSet<u32> = station_records
        .iter()
        .map(|row| {
            row.get(STATIONS_COL_STATION_CD)
                .unwrap()
                .parse::<u32>()
                .unwrap()
        })
        .collect();

    let mut rdr = ReaderBuilder::new().from_path(data_path.join("2!lines.csv"))?;
    let line_records: Vec<StringRecord> = rdr.records().collect::<Result<Vec<_>, _>>()?;
    let line_ids: HashSet<u32> = line_records
        .iter()
        .map(|row| row.get(LINES_COL_LINE_CD).unwrap().parse::<u32>().unwrap())
        .collect();

    let mut rdr = ReaderBuilder::new().from_path(data_path.join("4!types.csv"))?;
    let records: Vec<StringRecord> = rdr.records().collect::<Result<Vec<_>, _>>()?;
    let type_ids: HashSet<u32> = records
        .iter()
        .map(|row| row.get(1).unwrap().parse::<u32>().unwrap())
        .collect();

    // Keep the evidence attached to its actual canonical type, rather than a
    // silently mistyped numeric ID (e.g. commuter express vs holiday S-TRAIN).
    let type_names: std::collections::HashMap<i32, &str> = records
        .iter()
        .map(|row| (row[1].parse().unwrap(), &row[2]))
        .collect();
    let mut rules_reader =
        ReaderBuilder::new().from_path(data_path.join("route_service_rules.csv"))?;
    let headers = rules_reader.headers()?.clone();
    let column = |name| headers.iter().position(|h| h == name).expect(name);
    for row in rules_reader.records() {
        let row = row?;
        let type_cd = row[column("type_cd")].parse()?;
        assert_eq!(
            type_names.get(&type_cd).copied(),
            Some(&row[column("type_name")]),
            "service rule name does not match canonical type {type_cd}"
        );
        assert!(
            row[column("source")].starts_with("https://"),
            "missing rule source"
        );
        assert!(
            !row[column("reason")].trim().is_empty(),
            "missing rule reason"
        );
        assert!(
            !row[column("checked_on")].trim().is_empty(),
            "missing rule verification date"
        );
    }

    let mut rdr = ReaderBuilder::new().from_path(data_path.join("5!station_station_types.csv"))?;
    let records: Vec<StringRecord> = rdr.records().collect::<Result<_, _>>()?;
    let station_groups = station_group_ids(&station_records)?;
    let mut service_groups = HashSet::new();
    let mut stops = HashSet::new();
    for row in &records {
        let (Some(ty), Some(group)) = (number(&row[2]), number(&row[3])) else {
            continue;
        };
        service_groups.insert((ty, group));
        if is_stoppable(&row[4]) {
            if let Some(&station_group) = number(&row[1]).and_then(|cd| station_groups.get(&cd)) {
                stops.insert((ty, station_group));
            }
        }
    }

    let mut direction_errors = Vec::new();
    let mut directional_groups = HashSet::new();
    let mut rules = ServiceRuleMap::new();
    for rule in parse_service_rules(&std::fs::read_to_string(
        data_path.join("route_service_rules.csv"),
    )?)? {
        assert!(
            type_ids.contains(&(rule.type_cd as u32)),
            "unknown rule type"
        );
        assert!(
            rule.boarding_wait_seconds.is_none_or(|w| w >= 0),
            "negative wait"
        );
        assert!(
            rule.manual_direction.is_none() || rule.requires_timetable,
            "manual direction on automatically routed service {}",
            rule.type_cd
        );
        if let Some(group) = rule.line_group_id {
            if !service_groups.contains(&(rule.type_cd, group)) {
                direction_errors.push(format!(
                    "unknown service rule group {group} for type {}",
                    rule.type_cd
                ));
            }
            if rule.service_direction.is_some() {
                if service_groups
                    .iter()
                    .any(|&(ty, g)| g == group && ty != rule.type_cd)
                {
                    direction_errors.push(format!(
                        "direction must cover the entire line group {group}"
                    ));
                }
                directional_groups.insert(group);
            }
        } else if rule.service_direction.is_some() {
            direction_errors.push(format!(
                "service direction needs a line group for type {}",
                rule.type_cd
            ));
        }
        assert!(
            rules
                .insert((rule.type_cd, rule.line_group_id), rule)
                .is_none(),
            "duplicate service rule"
        );
    }
    direction_errors.extend(validate_directional_groups(
        &directional_groups,
        &records,
        &station_records,
        &station_groups,
        &line_records,
    ));
    validate_manual_directions(&records, &station_records, &line_records, &type_ids, &rules);
    let mut seen = HashSet::new();
    for rule in stationapi::domain::service_rules::parse_stop_rules(&std::fs::read_to_string(
        data_path.join("route_stop_rules.csv"),
    )?)? {
        let key = (rule.type_cd, rule.station_group_id);
        assert!(
            type_ids.contains(&(rule.type_cd as u32)),
            "unknown stop rule type"
        );
        assert!(stops.contains(&key), "no matching stop for rule {key:?}");
        assert!(seen.insert(key), "duplicate stop rule {key:?}");
    }

    for record in &records {
        let line = || record.iter().collect::<Vec<&str>>().join(",");

        let station_cd: u32 = match record.get(1).and_then(|v| v.parse().ok()) {
            Some(id) => id,
            None => {
                println!("[INVALID] Failed to parse station_cd from row: {}", line());
                invalid_station_ids.push(line());
                continue;
            }
        };
        let type_cd: u32 = match record.get(2).and_then(|v| v.parse().ok()) {
            Some(id) => id,
            None => {
                println!("[INVALID] Failed to parse type_cd from row: {}", line());
                invalid_type_ids.push(line());
                continue;
            }
        };

        if !station_ids.contains(&station_cd) {
            println!("[INVALID] Unrecognized Station ID {:?} Found!", station_cd);
            invalid_station_ids.push(line());
        }
        if !type_ids.contains(&type_cd) {
            println!("[INVALID] Unrecognized Type ID {:?} Found!", type_cd);
            invalid_type_ids.push(line());
        }
    }

    // `3!stations.csv` の各行について、紐づく `line_cd` が
    // `2!lines.csv` に存在することを検証する (#1030)。
    for record in &station_records {
        let line = || record.iter().collect::<Vec<&str>>().join(",");

        let line_cd: u32 = match record
            .get(STATIONS_COL_LINE_CD)
            .and_then(|v| v.parse().ok())
        {
            Some(id) => id,
            None => {
                println!("[INVALID] Failed to parse line_cd from row: {}", line());
                invalid_line_ids.push(line());
                continue;
            }
        };

        if !line_ids.contains(&line_cd) {
            println!("[INVALID] Unrecognized Line ID {:?} Found!", line_cd);
            invalid_line_ids.push(line());
        }
    }

    let mut invalid_station_orders = validate_station_orders(&station_records);
    invalid_station_orders.extend(validate_hakone_service_order(&records, &station_records));
    for message in &invalid_station_orders {
        println!("[INVALID] {message}");
    }

    let mut rdr = ReaderBuilder::new().from_path(data_path.join("8!connections.csv"))?;
    let connection_records: Vec<StringRecord> = rdr.records().collect::<Result<Vec<_>, _>>()?;
    let invalid_connections = validate_connections(&connection_records, &station_ids);
    for message in &invalid_connections {
        println!("[INVALID] {message}");
    }

    let has_err = !invalid_station_ids.is_empty()
        || !invalid_type_ids.is_empty()
        || !invalid_line_ids.is_empty()
        || !invalid_station_orders.is_empty()
        || !invalid_connections.is_empty()
        || !direction_errors.is_empty();

    if has_err {
        let report = build_markdown_report(
            &invalid_station_ids,
            &invalid_type_ids,
            &invalid_line_ids,
            &invalid_station_orders,
            &invalid_connections,
            &direction_errors,
        );
        let report_path =
            std::env::var("VALIDATION_REPORT_PATH").unwrap_or("/tmp/validation_report.md".into());
        std::fs::write(&report_path, &report)?;
        eprintln!("Validation report written to {}", report_path);
        panic!("[FATAL] Verification hasn't been passed!");
    }

    println!("[VALID] No errors reported.");
    Ok(())
}

/// build.rs と同じく、前後の空白を除いて整数として照合する。
fn number(value: &str) -> Option<i32> {
    value.trim().parse().ok()
}

fn station_group_ids(
    station_records: &[StringRecord],
) -> Result<HashMap<i32, i32>, std::num::ParseIntError> {
    station_records
        .iter()
        .map(|r| {
            Ok((
                r[STATIONS_COL_STATION_CD].trim().parse()?,
                r[STATIONS_COL_STATION_G_CD].trim().parse()?,
            ))
        })
        .collect()
}

/// line_group_rows と同じく有効な駅・路線を CSV 順で取り出す。通過駅も
/// 経路探索の環状判定に使うため、停車駅だけに絞らない。
fn validate_directional_groups(
    groups: &HashSet<i32>,
    services: &[StringRecord],
    stations: &[StringRecord],
    station_groups: &HashMap<i32, i32>,
    lines: &[StringRecord],
) -> Vec<String> {
    let mut errors = Vec::new();
    let active_lines: HashSet<_> = lines
        .iter()
        .filter(|r| number(&r[LINES_COL_E_STATUS]).unwrap_or(0) == 0)
        .filter_map(|r| number(&r[LINES_COL_LINE_CD]))
        .collect();
    let active_stations: HashMap<_, _> = stations
        .iter()
        .filter(|r| {
            number(&r[STATIONS_COL_E_STATUS]).unwrap_or(0) == 0
                && number(&r[STATIONS_COL_LINE_CD]).is_some_and(|line| active_lines.contains(&line))
        })
        .filter_map(|r| Some((number(&r[STATIONS_COL_STATION_CD])?, r)))
        .collect();
    let mut patterns = HashMap::<i32, Vec<_>>::new();
    for row in services {
        let Some(group) = number(&row[3]).filter(|g| groups.contains(g)) else {
            continue;
        };
        if let Some((&cd, &station)) =
            number(&row[1]).and_then(|cd| active_stations.get_key_value(&cd))
        {
            patterns.entry(group).or_default().push((cd, station));
        }
    }
    for (group, stops) in patterns {
        // 旭川など直通の接続駅は、路線別の駅が隣接している。
        let mut seen = HashSet::new();
        let mut previous = None;
        let mut coordinates = Vec::with_capacity(stops.len());
        for (station_cd, stop) in &stops {
            let id = station_groups[station_cd];
            if previous != Some(id) {
                if !seen.insert(id) {
                    errors.push(format!(
                        "directional line group {group} revisits station group {id}"
                    ));
                }
                previous = Some(id);
            }
            match (
                stop[STATIONS_COL_LAT].trim().parse::<f64>(),
                stop[STATIONS_COL_LON].trim().parse::<f64>(),
            ) {
                (Ok(lat), Ok(lon)) if lat.is_finite() && lon.is_finite() => {
                    coordinates.push((lat, lon))
                }
                _ => errors.push(format!(
                    "directional line group {group} has invalid coordinates at station {station_cd}"
                )),
            }
        }
        // 欠損した駅を飛ばして環状判定すると、実際とは異なる駅間距離になる。
        if coordinates.len() == stops.len()
            && stationapi::domain::arrival_estimation::is_circular_geometry(&coordinates, |&c| c)
        {
            errors.push(format!("directional line group {group} is circular"));
        }
    }
    errors.sort();
    errors
}

/// build.rs と同じ数値変換を行い、通過（1）の場合だけ停車行から外す。
fn is_stoppable(pass: &str) -> bool {
    number(pass) != Some(1)
}

/// 手動候補は乗車駅の種別、自動探索と到達判定は系統の先頭の種別で規則を引く。
fn validate_manual_directions(
    services: &[StringRecord],
    stations: &[StringRecord],
    lines: &[StringRecord],
    type_ids: &HashSet<u32>,
    rules: &ServiceRuleMap,
) {
    // build.rs の駅索引と repository::line_group_rows と同じく、座標を
    // 読めない駅、無効な駅・路線、参照先のない行を先頭にしない。
    let active_lines: HashMap<_, _> = lines
        .iter()
        .filter_map(|r| {
            Some((
                number(&r[LINES_COL_LINE_CD])?,
                number(&r[LINES_COL_E_STATUS]).unwrap_or(0) == 0,
            ))
        })
        .collect();
    let active_stations: HashMap<_, _> = stations
        .iter()
        .filter(|r| {
            r[STATIONS_COL_LON].trim().parse::<f64>().is_ok()
                && r[STATIONS_COL_LAT].trim().parse::<f64>().is_ok()
        })
        .filter_map(|r| {
            let line = number(&r[STATIONS_COL_LINE_CD]).unwrap_or(0);
            let enabled = number(&r[STATIONS_COL_E_STATUS]).unwrap_or(0) == 0
                && active_lines.get(&line) == Some(&true);
            Some((number(&r[STATIONS_COL_STATION_CD])?, enabled))
        })
        .collect();

    // 正規 CSV の行順が sst.id 順。通過駅も含めて先頭を決める。
    let mut first_types = HashMap::new();
    for row in services {
        let (Some(station), Some(ty), Some(group)) =
            (number(&row[1]), number(&row[2]), number(&row[3]))
        else {
            continue;
        };
        if !type_ids.contains(&(ty as u32)) || active_stations.get(&station) != Some(&true) {
            continue;
        }
        let first = *first_types.entry(group).or_insert(ty);
        if lookup_service_rule(rules, ty, Some(group)).is_some_and(|r| r.manual_direction.is_some())
        {
            assert!(
                lookup_service_rule(rules, first, Some(group)).is_some_and(|r| r.requires_timetable),
                "manual direction on automatically routed group {group} (type {ty}, first type {first})"
            );
        }
    }
}

/// `EXPECTED_CONSECUTIVE_STATION_ORDERS` の各エントリについて、対象路線を
/// API と同じ `ORDER BY e_sort, station_cd` で並べたとき期待の駅列が
/// この順で連続して現れることを検証する。
fn validate_station_orders(station_records: &[StringRecord]) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();

    for &(line_cd, expected) in EXPECTED_CONSECUTIVE_STATION_ORDERS {
        // (e_sort, station_cd) で昇順ソート(SQL の ORDER BY と同じタイブレーク)。
        let mut line_stations: Vec<(u32, u32)> = station_records
            .iter()
            .filter(|row| {
                row.get(STATIONS_COL_LINE_CD)
                    .and_then(|v| v.parse::<u32>().ok())
                    == Some(line_cd)
                    && row.get(STATIONS_COL_E_STATUS) == Some("0")
            })
            .filter_map(|row| {
                let e_sort = row
                    .get(STATIONS_COL_E_SORT)
                    .and_then(|v| v.parse::<u32>().ok())?;
                let station_cd = row
                    .get(STATIONS_COL_STATION_CD)
                    .and_then(|v| v.parse::<u32>().ok())?;
                Some((e_sort, station_cd))
            })
            .collect();
        line_stations.sort_unstable();
        let ordered: Vec<u32> = line_stations.iter().map(|&(_, cd)| cd).collect();

        let Some(start) = ordered.iter().position(|&cd| cd == expected[0]) else {
            errors.push(format!(
                "line_cd {line_cd}: station_cd {} が見つかりません",
                expected[0]
            ));
            continue;
        };
        let actual = &ordered[start..(start + expected.len()).min(ordered.len())];
        if actual != expected {
            errors.push(format!(
                "line_cd {line_cd}: e_sort 順で {expected:?} の並びを期待しましたが {actual:?} でした。\
                 e_sort の重複や採番ミスで経路の並び順が崩れると、到着推定(ETA)から駅が欠落します"
            ));
        }
    }

    // 循環線の両端は同じ広電本社前の駅グループを参照する。
    let group = |id: &str| {
        station_records
            .iter()
            .find(|row| {
                row.get(STATIONS_COL_STATION_CD) == Some(id)
                    && row.get(STATIONS_COL_E_STATUS) == Some("0")
            })
            .and_then(|row| row.get(STATIONS_COL_STATION_G_CD))
            .and_then(|value| value.parse::<u32>().ok())
    };
    match (group("9971901"), group("9971922")) {
        (Some(first), Some(last)) if first == last => {}
        _ => errors.push(
            "line_cd 99719: 両端 9971901 と 9971922 は同じ駅グループを参照する必要があります"
                .to_owned(),
        ),
    }

    errors
}

/// 系統975の有効駅をCSV行順で検査する。路線のe_sortとは独立した順序。
fn validate_hakone_service_order(
    records: &[StringRecord],
    station_records: &[StringRecord],
) -> Vec<String> {
    let active_ids: HashSet<&str> = station_records
        .iter()
        .filter(|row| row.get(STATIONS_COL_E_STATUS) == Some("0"))
        .filter_map(|row| row.get(STATIONS_COL_STATION_CD))
        .collect();
    let service_rows: Vec<&StringRecord> = records
        .iter()
        .filter(|row| row.get(3) == Some("975"))
        .filter(|row| row.get(1).is_some_and(|id| active_ids.contains(id)))
        .collect();
    let mut errors = Vec::new();
    for row in &service_rows {
        if row.get(2) != Some("101") {
            errors.push(format!(
                "line_group_cd 975: station_cd {} の type_cd は101である必要があります",
                row.get(1).unwrap_or("")
            ));
        }
    }
    let ordered: Vec<&str> = service_rows.iter().filter_map(|row| row.get(1)).collect();
    let expected = [
        "9933906", "9933912", "9933907", "9933913", "9933914", "9933908",
    ];
    for station_id in expected {
        let count = ordered.iter().filter(|&&id| id == station_id).count();
        if count != 1 {
            errors.push(format!(
                "line_group_cd 975: station_cd {station_id} は1行必要ですが {count} 行あります"
            ));
        }
    }
    if !ordered
        .windows(expected.len())
        .any(|window| window == expected)
    {
        errors.push(format!(
            "line_group_cd 975: CSV行順に {expected:?} の連続した並びが必要です"
        ));
    }
    errors
}

/// `8!connections.csv` (手で直した駅間の線路の長さ) の各行について、両駅が
/// `3!stations.csv` にあり、別の駅で、長さが 0 以上の数値で、同じ組
/// (向きを問わない) が 2 行無いことを検証する。preprocessor はこの値を
/// 国土数値情報から求めた値より優先する。
fn validate_connections(records: &[StringRecord], station_ids: &HashSet<u32>) -> Vec<String> {
    const COL_STATION_CD1: usize = 1;
    const COL_STATION_CD2: usize = 2;
    const COL_DISTANCE: usize = 3;

    let mut errors: Vec<String> = Vec::new();
    let mut seen: HashSet<(u32, u32)> = HashSet::new();
    for record in records {
        let line = record.iter().collect::<Vec<&str>>().join(",");
        let station = |i: usize| record.get(i).and_then(|v| v.trim().parse::<u32>().ok());
        let (Some(a), Some(b)) = (station(COL_STATION_CD1), station(COL_STATION_CD2)) else {
            errors.push(format!("8!connections.csv: 駅コードを読めません: {line}"));
            continue;
        };
        for cd in [a, b] {
            if !station_ids.contains(&cd) {
                errors.push(format!(
                    "8!connections.csv: 存在しない station_cd {cd} を参照しています: {line}"
                ));
            }
        }
        if a == b {
            errors.push(format!("8!connections.csv: 同じ駅どうしの行です: {line}"));
        }
        let distance = record
            .get(COL_DISTANCE)
            .and_then(|v| v.trim().parse::<f64>().ok());
        if !distance.is_some_and(|d| d.is_finite() && d >= 0.0) {
            errors.push(format!(
                "8!connections.csv: distance が 0 以上の数値ではありません: {line}"
            ));
        }
        if !seen.insert((a.min(b), a.max(b))) {
            errors.push(format!(
                "8!connections.csv: 同じ駅の組 (向きを問わない) が 2 行あります: {line}"
            ));
        }
    }
    errors
}

/// 参照・駅順・駅間距離の検証エラーをレビュー用のMarkdownへまとめる。
fn build_markdown_report(
    invalid_station_ids: &[String],
    invalid_type_ids: &[String],
    invalid_line_ids: &[String],
    invalid_station_orders: &[String],
    invalid_connections: &[String],
    direction_errors: &[String],
) -> String {
    let mut md = String::new();

    md.push_str("<!-- data-validator -->\n");
    md.push_str("## :x: データ整合性チェックに失敗しました\n\n");

    if !invalid_station_ids.is_empty() || !invalid_type_ids.is_empty() {
        md.push_str(
            "`5!station_station_types.csv` に存在しない外部キーへの参照が含まれています。\n\n",
        );
    }

    if !invalid_line_ids.is_empty() {
        md.push_str(
            "`3!stations.csv` に `2!lines.csv` に存在しない外部キーへの参照が含まれています。\n\n",
        );
    }

    if !invalid_station_ids.is_empty() {
        md.push_str(&format!(
            "### 不正な Station ID ({} 件)\n\n",
            invalid_station_ids.len()
        ));
        md.push_str("`3!stations.csv` に存在しない `station_cd` が参照されています。\n\n");
        md.push_str("<details>\n<summary>該当レコード一覧</summary>\n\n");
        md.push_str("| 行データ |\n|---|\n");
        for line in invalid_station_ids {
            md.push_str(&format!("| `{}` |\n", escape_markdown_cell(line)));
        }
        md.push_str("\n</details>\n\n");
    }

    if !invalid_type_ids.is_empty() {
        md.push_str(&format!(
            "### 不正な Type ID ({} 件)\n\n",
            invalid_type_ids.len()
        ));
        md.push_str("`4!types.csv` に存在しない `type_cd` が参照されています。\n\n");
        md.push_str("<details>\n<summary>該当レコード一覧</summary>\n\n");
        md.push_str("| 行データ |\n|---|\n");
        for line in invalid_type_ids {
            md.push_str(&format!("| `{}` |\n", escape_markdown_cell(line)));
        }
        md.push_str("\n</details>\n\n");
    }

    if !invalid_line_ids.is_empty() {
        md.push_str(&format!(
            "### 不正な Line ID ({} 件)\n\n",
            invalid_line_ids.len()
        ));
        md.push_str("`2!lines.csv` に存在しない `line_cd` が参照されています。\n\n");
        md.push_str("<details>\n<summary>該当レコード一覧</summary>\n\n");
        md.push_str("| 行データ |\n|---|\n");
        for line in invalid_line_ids {
            md.push_str(&format!("| `{}` |\n", escape_markdown_cell(line)));
        }
        md.push_str("\n</details>\n\n");
    }

    if !invalid_station_orders.is_empty() {
        md.push_str(&format!(
            "### 駅の並び順エラー ({} 件)\n\n",
            invalid_station_orders.len()
        ));
        md.push_str(
            "`3!stations.csv` の駅順・循環線の両端の駅グループ、または系統975のCSV行順が期待値と一致しません。\n\n",
        );
        for message in invalid_station_orders {
            md.push_str(&format!("- {}\n", escape_markdown_cell(message)));
        }
        md.push('\n');
    }

    if !invalid_connections.is_empty() {
        md.push_str(&format!(
            "### 駅間の線路の長さのエラー ({} 件)\n\n",
            invalid_connections.len()
        ));
        md.push_str("`8!connections.csv` の行が不正です。\n\n");
        for message in invalid_connections {
            md.push_str(&format!("- {}\n", escape_markdown_cell(message)));
        }
        md.push('\n');
    }

    if !direction_errors.is_empty() {
        md.push_str("### 運行規則のエラー\n\n");
        for message in direction_errors {
            md.push_str(&format!("- {}\n", escape_markdown_cell(message)));
        }
    }
    md
}

fn escape_markdown_cell(s: &str) -> String {
    s.replace('`', "&#96;").replace('|', "&#124;")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ヘッダー付きCSVをテスト用レコード列へ読み込む。
    fn records(text: &str) -> Vec<StringRecord> {
        ReaderBuilder::new()
            .from_reader(text.as_bytes())
            .records()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn check_service_directions(groups: &[i32], services: &[StringRecord]) -> String {
        let stations = records(include_str!("../../data/3!stations.csv"));
        check_station_rows(groups, services, &stations)
    }

    fn check_station_rows(
        groups: &[i32],
        services: &[StringRecord],
        stations: &[StringRecord],
    ) -> String {
        validate_directional_groups(
            &groups.iter().copied().collect(),
            services,
            stations,
            &station_group_ids(stations).unwrap(),
            &records(include_str!("../../data/2!lines.csv")),
        )
        .join("\n")
    }

    #[test]
    fn soya_allows_adjacent_asahikawa_rows_and_leaves_other_groups_unrestricted() {
        assert!(check_service_directions(
            &[271, 272],
            &records(include_str!("../../data/5!station_station_types.csv")),
        )
        .is_empty());
    }

    #[test]
    fn direction_rejects_yamanote_without_a_repeated_endpoint() {
        assert!(check_service_directions(
            &[363],
            &records(include_str!("../../data/5!station_station_types.csv")),
        )
        .contains("directional line group 363 is circular"));
    }

    #[test]
    fn direction_rejects_non_adjacent_visits_even_with_different_station_codes() {
        let services = records(
            "id,station_cd,type_cd,line_group_cd,pass
DEFAULT,1110342,217,272,0
DEFAULT,1111502,217,272,1
DEFAULT,1111501,217,272,0
DEFAULT,1111553,217,272,0",
        );
        assert!(
            check_service_directions(&[272], &services).contains("revisits station group 1110342")
        );
    }

    fn set_station_field(stations: &mut [StringRecord], cd: &str, column: usize, value: &str) {
        let row = stations
            .iter_mut()
            .find(|r| &r[STATIONS_COL_STATION_CD] == cd)
            .unwrap();
        let mut fields: Vec<_> = row.iter().collect();
        fields[column] = value;
        *row = StringRecord::from(fields);
    }

    #[test]
    fn direction_compares_numeric_station_groups_for_adjacent_and_return_visits() {
        let mut stations = records(include_str!("../../data/3!stations.csv"));
        set_station_field(
            &mut stations,
            "1111501",
            STATIONS_COL_STATION_G_CD,
            "01110342",
        );
        let mut services = records(
            "id,station_cd,type_cd,line_group_cd,pass
DEFAULT,1110342,217,272,0
DEFAULT,1111501,217,272,0
DEFAULT,1111502,217,272,1",
        );
        assert!(check_station_rows(&[272], &services, &stations).is_empty());
        services.swap(1, 2);
        assert_eq!(
            check_station_rows(&[272], &services, &stations),
            "directional line group 272 revisits station group 1110342"
        );
    }

    #[test]
    fn direction_keeps_intermediate_stations_with_padded_codes() {
        let mut stations = records(include_str!("../../data/3!stations.csv"));
        set_station_field(&mut stations, "1111502", STATIONS_COL_LINE_CD, "011115");
        let services = records(
            "id,station_cd,type_cd,line_group_cd,pass
DEFAULT,1110342,217,272,0
DEFAULT,01111502,217, 272 ,1
DEFAULT,1111501,217,272,0",
        );
        assert_eq!(
            check_station_rows(&[272], &services, &stations),
            "directional line group 272 revisits station group 1110342"
        );
    }

    #[test]
    fn direction_trims_coordinates_and_reports_invalid_stations_without_partial_geometry() {
        let services = records(include_str!("../../data/5!station_station_types.csv"));
        let mut stations = records(include_str!("../../data/3!stations.csv"));
        set_station_field(&mut stations, "1130201", STATIONS_COL_LAT, " 35.6197 ");
        set_station_field(&mut stations, "1130201", STATIONS_COL_LON, " 139.7285 ");
        assert_eq!(
            check_station_rows(&[363], &services, &stations),
            "directional line group 363 is circular"
        );

        set_station_field(&mut stations, "1130201", STATIONS_COL_LAT, "");
        set_station_field(&mut stations, "1130202", STATIONS_COL_LON, "invalid");
        set_station_field(&mut stations, "1130203", STATIONS_COL_LAT, "NaN");
        set_station_field(&mut stations, "1130204", STATIONS_COL_LON, "inf");
        set_station_field(
            &mut stations,
            "1111502",
            STATIONS_COL_STATION_G_CD,
            "1110315",
        );
        assert_eq!(
            check_station_rows(&[272, 363], &services, &stations),
            "directional line group 272 revisits station group 1110315\n\
             directional line group 363 has invalid coordinates at station 1130201\n\
             directional line group 363 has invalid coordinates at station 1130202\n\
             directional line group 363 has invalid coordinates at station 1130203\n\
             directional line group 363 has invalid coordinates at station 1130204"
        );
    }

    #[test]
    fn direction_rejects_a_closed_loop_before_trimming_the_endpoint() {
        let services = records(
            "id,station_cd,type_cd,line_group_cd,pass
DEFAULT,1110315,216,271,0
DEFAULT,1111553,216,271,0
DEFAULT,1110315,216,271,0",
        );
        assert!(
            check_service_directions(&[271], &services).contains("revisits station group 1110315")
        );
    }

    #[test]
    fn only_numeric_pass_one_excludes_a_stop() {
        for pass in ["1", "01", " 1 "] {
            assert!(!is_stoppable(pass), "{pass:?}");
        }
        for pass in ["0", "2", "3", "4", "5", ""] {
            assert!(is_stoppable(pass), "{pass:?}");
        }
    }

    // 系統181と同じ種別変更を再現。無効な駅・路線の次の通過駅が先頭になる。
    fn check_directions(rule_rows: &str) {
        let lines = [("10", "0"), ("20", "3")].map(|(id, status)| {
            let mut row = vec![""; LINES_COL_E_STATUS + 1];
            row[LINES_COL_LINE_CD] = id;
            row[LINES_COL_E_STATUS] = status;
            StringRecord::from(row)
        });
        let stations = [
            ("1", "10", "1"),
            ("2", "20", "0"),
            ("4", "10", "0"),
            ("3", "10", "0"),
            ("5", "10", "0"),
        ]
        .map(|(id, line, status)| {
            let mut row = vec![""; STATIONS_COL_E_STATUS + 1];
            row[STATIONS_COL_STATION_CD] = id;
            row[STATIONS_COL_LINE_CD] = line;
            row[STATIONS_COL_E_STATUS] = status;
            row[STATIONS_COL_LAT] = "35";
            row[STATIONS_COL_LON] = "139";
            StringRecord::from(row)
        });
        let services = records(
            "id,station_cd,type_cd,line_group_cd,pass
DEFAULT,1,102,181,0
DEFAULT,2,102,181,0
DEFAULT,4,300,181,1
DEFAULT,3,102,1310,0
DEFAULT,3,102,181,0
DEFAULT,5,102,181,0
DEFAULT,5,102,1310,0",
        );
        let rules = parse_service_rules(&format!(
            "type_cd,line_group_id,requires_timetable,manual_direction\n{rule_rows}"
        ))
        .unwrap()
        .into_iter()
        .map(|r| ((r.type_cd, r.line_group_id), r))
        .collect();
        validate_manual_directions(
            &services,
            &stations,
            &lines,
            &HashSet::from([102, 300]),
            &rules,
        );
    }

    #[test]
    #[should_panic(expected = "automatically routed group 181 (type 102, first type 300)")]
    fn direction_on_later_type_requires_exclusion_of_the_group() {
        check_directions("102,181,true,forward");
    }

    #[test]
    #[should_panic(expected = "automatically routed group 181 (type 102, first type 300)")]
    fn type_wide_direction_checks_every_group_and_the_first_type_override() {
        check_directions("102,,true,reverse\n300,,true,\n300,181,false,");
    }

    #[test]
    fn direction_respects_group_exclusion_and_overrides() {
        check_directions("102,181,true,forward\n300,181,true,");
        check_directions("102,,true,reverse\n102,181,false,");
    }

    /// 循環線の駅順が正しくても両端の駅グループ不一致を検出する。
    #[test]
    fn loop_endpoints_must_share_a_station_group() {
        let mut stations = records(include_str!("../../data/3!stations.csv"));
        assert!(validate_station_orders(&stations).is_empty());
        let endpoint = stations
            .iter_mut()
            .find(|row| row.get(0) == Some("9971922"))
            .unwrap();
        let mut fields: Vec<String> = endpoint.iter().map(str::to_owned).collect();
        fields[STATIONS_COL_STATION_G_CD] = "9971001".to_owned();
        *endpoint = StringRecord::from(fields);
        assert!(validate_station_orders(&stations)
            .iter()
            .any(|error| error.contains("同じ駅グループ")));
    }

    /// 路線の駅順とは独立して6駅の欠落・重複・入れ替え・種別と系統の変更を検出する。
    #[test]
    fn hakone_service_order_is_independent_of_station_sort_order() {
        let stations = records(include_str!("../../data/3!stations.csv"));
        let services = records(include_str!("../../data/5!station_station_types.csv"));
        assert!(validate_hakone_service_order(&services, &stations).is_empty());
        assert!(validate_station_orders(&stations).is_empty());
        let targets = [
            "9933906", "9933912", "9933907", "9933913", "9933914", "9933908",
        ];
        for station_id in targets {
            let position = services
                .iter()
                .position(|row| row.get(3) == Some("975") && row.get(1) == Some(station_id))
                .unwrap();
            let mut changed = services.clone();
            changed.remove(position);
            assert!(!validate_hakone_service_order(&changed, &stations).is_empty());

            // 正しい連続列を残して、各対象駅を列の前・後に重複させる。
            for insertion in [0, services.len()] {
                let mut changed = services.clone();
                changed.insert(insertion, services[position].clone());
                assert!(!validate_hakone_service_order(&changed, &stations).is_empty());
            }

            for column in [2, 3] {
                let mut changed = services.clone();
                let mut fields: Vec<String> = changed[position].iter().map(str::to_owned).collect();
                fields[column] = if column == 2 { "100" } else { "974" }.to_owned();
                changed[position] = StringRecord::from(fields.clone());
                assert!(!validate_hakone_service_order(&changed, &stations).is_empty());
                if column == 2 {
                    // 駅の欠落ではなく、異なる種別の追加行でも失敗する。
                    let mut added = services.clone();
                    added.push(StringRecord::from(fields));
                    assert!(!validate_hakone_service_order(&added, &stations).is_empty());
                }
            }
        }
        let positions: Vec<usize> = services
            .iter()
            .enumerate()
            .filter(|(_, row)| row.get(3) == Some("975") && targets.contains(&row.get(1).unwrap()))
            .map(|(index, _)| index)
            .collect();
        for pair in positions.windows(2) {
            let mut changed = services.clone();
            changed.swap(pair[0], pair[1]);
            assert!(!validate_hakone_service_order(&changed, &stations).is_empty());
        }
    }
}
