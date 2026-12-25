//! GraphQL スキーマ。BFF が担っていた変換を Worker 側で直接行う。
//! 公開スキーマの正は schema/public.graphql。

pub mod enums;
pub mod query;
pub mod scalar;
pub mod types;

use async_graphql::{EmptyMutation, EmptySubscription, Schema};

use crate::Interactor;
use query::QueryRoot;

pub type AppSchema = Schema<QueryRoot, EmptyMutation, EmptySubscription>;

pub fn build_schema(interactor: Interactor) -> AppSchema {
    Schema::build(QueryRoot, EmptyMutation, EmptySubscription)
        .data(interactor)
        .finish()
}

#[cfg(test)]
mod selection_tests {
    use async_graphql::Request;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn bus_licenses_match_public_registration_metadata() {
        let schema = super::build_schema(crate::interactor());
        let mut future =
            Box::pin(schema.execute(
                "{ busDataLicenses { id name operatorNames sourceUrl license licenseUrl } }",
            ));
        let Poll::Ready(response) = future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("in-memory query did not finish");
        };
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        let data = response.data.into_json().unwrap();
        let rows = data["busDataLicenses"].as_array().unwrap();
        let mut paths: std::collections::BTreeMap<_, _> = std::fs::read_dir("data/gtfs-feeds")
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
            .map(|p| (p.file_stem().unwrap().to_str().unwrap().to_owned(), p))
            .collect();
        assert_eq!(rows.len(), paths.len());
        for row in rows {
            let path = paths.remove(row["id"].as_str().unwrap()).unwrap();
            let feed: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(row["name"], feed["name"]);
            assert_eq!(row["sourceUrl"], feed["source"]);
            let operators = row["operatorNames"].as_array().unwrap();
            assert!(!operators.is_empty());
            if let Some(agencies) = feed["agencies"].as_object() {
                for agency in agencies.values() {
                    let company = &agency["company"];
                    let name = company.get("name_full").unwrap_or(&company["name"]);
                    assert!(operators.contains(name));
                }
            }
            let label = row["license"].as_str().unwrap();
            match feed["license"].as_str().unwrap() {
                "CC BY 4.0" => assert_eq!(
                    row["licenseUrl"],
                    "https://creativecommons.org/licenses/by/4.0/"
                ),
                "CC BY" => assert!(row["licenseUrl"].is_null()),
                value if value != label => assert_eq!(
                    value,
                    format!("{label}（{}）", row["licenseUrl"].as_str().unwrap())
                ),
                _ => {}
            }
        }
    }

    #[test]
    fn selected_fields_match_complete_enrichment_for_every_query() {
        let schema = super::build_schema(crate::interactor());
        let run = |query: &str, full: bool| {
            let mut request = Request::new(query);
            if full {
                request = request.data(super::query::FullFields);
            }
            let mut future = Box::pin(schema.execute(request));
            let Poll::Ready(response) = future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("in-memory query did not finish");
            };
            (response.data, response.errors)
        };
        for query in [
            "{ busDataLicenses { name license } }",
            "{ station(id: 1130101) { a: line { id } b: line { nameRomanIpa } } }",
            "{ stations(ids: [1130101,1130102]) { id trackDistanceFromPrevious lines { id } } }",
            "{ nearbyBusStops(latitude: 35.6812, longitude: 139.7671) { id line { id } } }",
            "{ stationsNearby(latitude: 35.6812, longitude: 139.7671, limit: 2) { id nameTtsSegments { surface } } }",
            "{ stationsByName(name: \"東京\", limit: 1) { id stationNumbers { stationNumber } } }",
            "{ stationGroupStations(groupId: 1130101) { nameRomanIpa lines { station { name stationNumbers { stationNumber } } } } }",
            "{ lineGroupStations(lineGroupId: 203) { id trainType { groupId } } }",
            "{ lineStations(lineId: 1002) { id line { lineSymbols { symbol } } } }",
            "{ lineListStations(lineIds: [1002]) { name nameKatakana } }",
            "{ lineGroupListStations(lineGroupIds: [203]) { line { station { trainType { name } } } } }",
            "{ line(lineId: 11302) { id nameRomanIpa } }",
            "{ lines(lineIds: [1002, 11302]) { id } }",
            "{ linesByName(name: \"山手\") { nameShort } }",
            "{ stationTrainTypes(stationId: 1130101) { name groupId } }",
            "{ estimateArrivalTimes(fromStationId: 1130205, toStationId: 1130208) { routes { stops { stationId stopsHere } } } }",
            "{ routes(fromStationGroupId: 1130101, toStationGroupId: 1130103) { routes { id } nextPageToken } }",
            "{ routeTypes(fromStationGroupId: 1130101, toStationGroupId: 1130103) { trainTypes { nameRomanIpa } } }",
            "{ connectedRoutes(fromStationGroupId: 1130205, toStationGroupId: 1130212) { totalSeconds legs { recommendedGroupId fromStation { name } toStation { lines { id } } } } }",
            "{ estimateArrivalTimes(fromStationId: 1130205, toStationId: 1130208) { routes { id } } }",
            "{ trainRoute(fromStationId: 1130101, toStationId: 1130103, lineGroupId: 203) { segments { stops maxSpeed station { id } } } }",
            "query { station(id: 1130101) { ...Labels ... on Station { line { id } } } } fragment Labels on Station { line { nameTtsSegments { surface } } }",
        ] {
            let (expected, errors) = run(query, true);
            assert!(errors.is_empty(), "{query}: {errors:?}");
            let (actual, errors) = run(query, false);
            assert!(errors.is_empty(), "{query}: {errors:?}");
            assert_eq!(actual, expected, "{query}");
        }
    }
}
