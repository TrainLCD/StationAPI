//! Explicit operating constraints, independent of route-ranking weights.
use super::entity::station::Station;
use serde::Deserialize;
use std::{collections::HashMap, sync::OnceLock};

/// Verified travel direction relative to the stored order of a line group.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ServiceDirection {
    Forward,
    Reverse,
}

pub use ServiceDirection as ManualDirection;

impl ServiceDirection {
    pub fn allows(self, forward: bool) -> bool {
        (self == Self::Forward) == forward
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ServiceRule {
    pub type_cd: i32,
    pub line_group_id: Option<i32>,
    pub requires_timetable: bool,
    pub boarding_wait_seconds: Option<i32>,
    pub service_direction: Option<ServiceDirection>,
    pub manual_direction: Option<ManualDirection>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct StopRule {
    pub type_cd: i32,
    pub station_group_id: i32,
    pub forward_board: bool,
    pub forward_alight: bool,
    pub reverse_board: bool,
    pub reverse_alight: bool,
}
/// Parse canonical service rules.
pub fn parse_service_rules(text: &str) -> Result<Vec<ServiceRule>, csv::Error> {
    csv::Reader::from_reader(text.as_bytes())
        .deserialize()
        .collect()
}
/// Parse canonical directional stop rules.
pub fn parse_stop_rules(text: &str) -> Result<Vec<StopRule>, csv::Error> {
    csv::Reader::from_reader(text.as_bytes())
        .deserialize()
        .collect()
}
pub type ServiceRuleMap = HashMap<(i32, Option<i32>), ServiceRule>;

/// Group-specific rules take precedence over type-wide rules, including in CSV validation.
pub fn lookup_service_rule(
    rules: &ServiceRuleMap,
    type_cd: i32,
    group: Option<i32>,
) -> Option<&ServiceRule> {
    rules
        .get(&(type_cd, group))
        .or_else(|| rules.get(&(type_cd, None)))
}

/// Look up a rule in the embedded CSV.
pub fn service_rule(type_cd: Option<i32>, group: Option<i32>) -> Option<&'static ServiceRule> {
    static RULES: OnceLock<ServiceRuleMap> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        parse_service_rules(include_str!("../../../data/route_service_rules.csv"))
            .expect("service rules")
            .into_iter()
            .map(|r| ((r.type_cd, r.line_group_id), r))
            .collect()
    });
    lookup_service_rule(rules, type_cd?, group)
}
fn stop_rule(station: &Station) -> Option<&'static StopRule> {
    static RULES: OnceLock<HashMap<(i32, i32), StopRule>> = OnceLock::new();
    RULES
        .get_or_init(|| {
            parse_stop_rules(include_str!("../../../data/route_stop_rules.csv"))
                .expect("stop rules")
                .into_iter()
                .map(|r| ((r.type_cd, r.station_group_id), r))
                .collect()
        })
        .get(&(station.type_cd?, station.station_g_cd))
}
/// Pickup permission in stored or reverse service direction.
pub fn board_allowed(station: &Station, forward: bool) -> bool {
    stop_rule(station).is_none_or(|r| {
        if forward {
            r.forward_board
        } else {
            r.reverse_board
        }
    })
}
/// Drop-off permission in stored or reverse service direction.
pub fn alight_allowed(station: &Station, forward: bool) -> bool {
    stop_rule(station).is_none_or(|r| {
        if forward {
            r.forward_alight
        } else {
            r.reverse_alight
        }
    })
}
/// One-way patterns can have no restricted stops, or share a type with the opposite pattern.
pub fn manual_ride_allowed(from: &Station, to: &Station, forward: bool) -> bool {
    service_rule(from.type_cd, from.line_group_cd)
        .and_then(|rule| rule.manual_direction)
        .is_none_or(|allowed| allowed.allows(forward))
        && board_allowed(from, forward)
        && alight_allowed(to, forward)
}

/// Wait at the actual boarding station.
pub fn boarding_wait(station: &Station) -> i32 {
    service_rule(station.type_cd, station.line_group_cd)
        .and_then(|r| r.boarding_wait_seconds)
        .unwrap_or_else(|| super::route_search::boarding_wait_seconds(station.kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn s_train_rules_cover_the_canonical_weekday_and_holiday_types() {
        let mut reader =
            csv::Reader::from_reader(include_str!("../../../data/4!types.csv").as_bytes());
        let headers = reader.headers().unwrap().clone();
        let type_column = headers.iter().position(|h| h == "type_cd").unwrap();
        let name_column = headers.iter().position(|h| h == "type_name").unwrap();
        let mut names = Vec::new();
        for record in reader.records() {
            let record = record.unwrap();
            let name = &record[name_column];
            if name.starts_with("S-TRAIN") {
                let type_cd = record[type_column].parse().unwrap();
                assert!(
                    service_rule(Some(type_cd), None).is_some_and(|r| r.requires_timetable),
                    "{name} must require timetable data"
                );
                names.push(name.to_owned());
            }
        }
        assert!(names.iter().any(|name| name.contains("平日")));
        assert!(names.iter().any(|name| name.contains("土休日")));
    }

    #[test]
    fn admission_is_specific_to_the_declared_service() {
        assert!(
            service_rule(Some(316), Some(406))
                .unwrap()
                .requires_timetable
        );
        assert!(
            service_rule(Some(379), Some(188))
                .unwrap()
                .requires_timetable
        );
        assert!(
            service_rule(Some(339), Some(92))
                .unwrap()
                .requires_timetable
        );
        // 317 is commuter express, not holiday S-TRAIN. The service name alone
        // does not justify excluding every commuter express nationwide.
        assert!(service_rule(Some(317), None).is_none());
        assert!(service_rule(Some(379), Some(184)).is_none());
        let rule = parse_stop_rules(include_str!("../../../data/route_stop_rules.csv"))
            .unwrap()
            .remove(0);
        assert!(!rule.forward_board && rule.forward_alight);
        assert!(!rule.reverse_board && !rule.reverse_alight);
    }
}
