use csv::StringRecord;
use stationapi::domain::service_rules::{parse_stop_rules, service_rule};
use std::path::Path;

fn records() -> Vec<StringRecord> {
    csv::Reader::from_path(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/5!station_station_types.csv"),
    )
    .unwrap()
    .records()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn matsuura_preserves_local_and_registers_the_rapid_pattern() {
    let rows = records();
    let local: Vec<_> = rows.iter().filter(|row| &row[3] == "1000099911").collect();
    assert_eq!(local.len(), 47);
    for (r, id) in local.into_iter().zip(9991101..=9991147) {
        assert_eq!(r[1].parse::<u32>().unwrap(), id);
        assert_eq!((&r[2], &r[4]), ("100", "0"));
    }
    let rapid: Vec<_> = rows.iter().filter(|row| &row[3] == "1310").collect();
    let stops = [
        9991130, 9991131, 9991133, 9991134, 9991135, 9991136, 9991137, 9991141, 9991142, 9991144,
        9991146, 9991147,
    ];
    assert_eq!(rapid.len(), 18);
    for (r, id) in rapid.into_iter().zip(9991130..=9991147) {
        assert_eq!(r[1].parse::<u32>().unwrap(), id);
        assert_eq!(&r[2], "102");
        let expected = if stops.contains(&id) {
            "0"
        } else if id == 9991138 {
            "2"
        } else {
            "1"
        };
        assert_eq!(&r[4], expected);
    }
    assert!(
        service_rule(Some(102), Some(1310))
            .unwrap()
            .requires_timetable
    );
    assert!(service_rule(Some(100), Some(1000099911)).is_none());
    assert!(service_rule(Some(102), None).is_none());
}

#[test]
fn uzushio_keeps_only_the_current_takamatsu_tokushima_segment() {
    let rows = records();
    let group: Vec<_> = rows.iter().filter(|row| &row[3] == "295").collect();
    assert_eq!(group.len(), 29);
    for (row, id) in group.into_iter().zip(1180201..=1180229) {
        assert_eq!(row[1].parse::<u32>().unwrap(), id);
        assert_eq!(&row[2], "221");
        if matches!(id, 1180201 | 1180206 | 1180229) {
            assert_eq!(&row[4], "0");
        }
    }
    assert!(service_rule(Some(221), Some(295)).is_none());
}

#[test]
fn timetable_rules_do_not_exclude_unrelated_services() {
    for (ty, group) in [(306, 445), (536, 1017)] {
        assert!(
            service_rule(Some(ty), Some(group))
                .unwrap()
                .requires_timetable
        );
        assert!(service_rule(Some(ty), None).is_none());
        assert!(records()
            .iter()
            .any(|r| r[2].parse::<i32>().unwrap() == ty && r[3].parse::<i32>().unwrap() == group));
    }
    assert!(service_rule(Some(306), Some(437)).is_none());
    let stops = parse_stop_rules(include_str!("../../data/route_stop_rules.csv")).unwrap();
    let rule = stops
        .iter()
        .find(|r| r.type_cd == 405 && r.station_group_id == 1130210)
        .unwrap();
    assert!(rule.forward_board && !rule.forward_alight);
    assert!(!rule.reverse_board && rule.reverse_alight);
}

#[test]
fn utsunomiya_rapid_after_20270104_preserves_local_and_limits_the_rapid() {
    use stationapi::domain::service_rules::ManualDirection;

    let rows = records();
    let rapid: Vec<_> = rows.iter().filter(|row| &row[3] == "576").collect();
    let local: Vec<_> = rows.iter().filter(|row| &row[3] == "978").collect();
    let pass = [9934502, 9934503, 9934504, 9934505, 9934508, 9934509];

    assert_eq!(rapid.len(), 12);
    for (row, id) in rapid.into_iter().zip(9934501..=9934512) {
        assert_eq!(row[1].parse::<u32>().unwrap(), id);
        assert_eq!(&row[2], "102");
        assert_eq!(&row[4], if pass.contains(&id) { "1" } else { "0" });
    }
    assert_eq!(local.len(), 19);
    for (row, id) in local.into_iter().zip(9934501..=9934519) {
        assert_eq!(row[1].parse::<u32>().unwrap(), id);
        assert_eq!((&row[2], &row[4]), ("101", "0"));
    }
    let rule = service_rule(Some(102), Some(576)).unwrap();
    assert!(rule.requires_timetable);
    assert_eq!(rule.manual_direction, Some(ManualDirection::Forward));
    assert!(rule.service_direction.is_none());
    assert!(service_rule(Some(102), None).is_none());
    assert!(service_rule(Some(102), Some(42)).is_none());
    assert!(service_rule(Some(101), Some(978)).is_none());
}
