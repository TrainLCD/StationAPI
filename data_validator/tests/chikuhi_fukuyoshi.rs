use std::path::Path;

use csv::StringRecord;
use stationapi::domain::service_rules::service_rule;

fn records(filename: &str) -> Vec<StringRecord> {
    csv::Reader::from_path(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../data")
            .join(filename),
    )
    .unwrap()
    .records()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn fukuyoshi_special_rapid_matches_official_holiday_stops() {
    let rows = records("5!station_station_types.csv");
    let regular: Vec<_> = rows.iter().filter(|row| &row[3] == "854").collect();
    let special: Vec<_> = rows.iter().filter(|row| &row[3] == "1315").collect();
    assert_eq!(regular.len(), 34);
    assert_eq!(special.len(), 34);
    let published: Vec<u32> = (9990501..=9990513)
        .chain([
            1190901, 1190904, 1190907, 1190911, 1190913, 1190915, 1190917, 1190918, 1190919,
            1190920,
        ])
        .collect();
    let weekday_only = [1190902, 1190903, 1190905, 1190906, 1190921];
    for (normal, variant) in regular.iter().zip(&special) {
        let code: u32 = normal[1].parse().unwrap();
        assert_eq!(normal[1], variant[1]);
        assert_eq!(&normal[2], "102");
        assert_eq!(&variant[2], "584");
        let expected_normal = if weekday_only.contains(&code) {
            "3"
        } else if code != 1190913 && published.contains(&code) {
            "0"
        } else {
            "1"
        };
        assert_eq!(&normal[4], expected_normal);
        assert_eq!(
            &variant[4],
            if published.contains(&code) { "0" } else { "1" }
        );
    }
    let stops: Vec<u32> = special
        .iter()
        .filter(|row| &row[4] == "0")
        .map(|row| row[1].parse().unwrap())
        .collect();
    assert_eq!(stops, published);
}

#[test]
fn fukuyoshi_pattern_is_bidirectional_and_requires_timetable() {
    let types = records("4!types.csv");
    let matching: Vec<_> = types.iter().filter(|row| &row[1] == "584").collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(&matching[0][8], "0");
    assert_eq!(&matching[0][9], "2");
    assert!(
        service_rule(Some(584), Some(1315))
            .unwrap()
            .requires_timetable
    );
    assert!(service_rule(Some(584), None).is_none());
    assert!(service_rule(Some(102), Some(854)).is_none());
}
