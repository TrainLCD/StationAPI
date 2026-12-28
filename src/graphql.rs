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

    fn company_name(company: &serde_json::Value) -> &str {
        company["name_full"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| company["name"].as_str().unwrap())
    }

    #[test]
    fn company_name_prefers_a_nonempty_full_name() {
        use serde_json::json;
        assert_eq!(company_name(&json!({"name":"A"})), "A");
        for (full, expected) in [(json!(null), "A"), (json!(""), "A"), (json!("AB"), "AB")] {
            assert_eq!(
                company_name(&json!({"name":"A","name_full":full})),
                expected
            );
        }
    }

    fn feed_operators(feed: &serde_json::Value) -> Vec<&serde_json::Value> {
        match feed["agencies"].as_object() {
            Some(agencies) if !agencies.is_empty() => agencies.values().collect(),
            _ => vec![feed],
        }
    }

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
        fn key(row: &serde_json::Value) -> (&str, &str) {
            (row["name"].as_str().unwrap(), row["id"].as_str().unwrap())
        }
        assert!(rows.windows(2).all(|pair| key(&pair[0]) < key(&pair[1])));
        let feeds: std::collections::BTreeMap<_, serde_json::Value> =
            std::fs::read_dir("data/gtfs-feeds")
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
                .map(|p| {
                    (
                        p.file_stem().unwrap().to_str().unwrap().to_owned(),
                        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap(),
                    )
                })
                .collect();
        assert_eq!(rows.len(), feeds.len());

        // 事業者コードだけの登録は CSV または別の登録から名前を引く。
        let mut companies = std::collections::HashMap::new();
        for record in csv::Reader::from_path("data/1!companies.csv")
            .unwrap()
            .deserialize()
        {
            let record: std::collections::HashMap<String, String> = record.unwrap();
            let full = &record["company_name_h"];
            companies.insert(
                record["company_cd"].parse::<i64>().unwrap(),
                if full.is_empty() {
                    record["company_name"].clone()
                } else {
                    full.clone()
                },
            );
        }
        for operator in feeds.values().flat_map(feed_operators) {
            if operator["company"].is_object() {
                companies.insert(
                    operator["company_cd"].as_i64().unwrap(),
                    company_name(&operator["company"]).to_owned(),
                );
            }
        }
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            let id = row["id"].as_str().unwrap();
            assert!(seen.insert(id), "{id}");
            let feed = &feeds[id];
            assert_eq!(row["name"], feed["name"]);
            assert_eq!(row["sourceUrl"], feed["source"]);
            let names: std::collections::BTreeSet<_> = feed_operators(feed)
                .into_iter()
                .map(|operator| &companies[&operator["company_cd"].as_i64().unwrap()])
                .collect();
            assert_eq!(row["operatorNames"], serde_json::json!(names), "{id}");

            let value = feed["license"].as_str().unwrap();
            let (label, url) = match value {
                "CC BY 4.0" => (value, Some("https://creativecommons.org/licenses/by/4.0/")),
                "CC BY 2.1 JP" => (
                    value,
                    Some("https://creativecommons.org/licenses/by/2.1/jp/"),
                ),
                "CC0" | "CC0 1.0" => (
                    value,
                    Some("https://creativecommons.org/publicdomain/zero/1.0/"),
                ),
                "公共交通オープンデータ基本ライセンス"
                | "Public Transportation Open Data Basic License" => (
                    value,
                    Some("https://developer.odpt.org/terms/data_basic_license.html"),
                ),
                "公共交通データHUBシステム利用規約" => (
                    value,
                    Some("https://www.ptd-hs.jp/static/PTD-HS-UserPolicy.pdf"),
                ),
                "公共データ利用規約第1.0版（PDL1.0）" => (
                    value,
                    Some("https://www.digital.go.jp/resources/open_data/public_data_license_v1.0"),
                ),
                _ => match value.strip_suffix('）').and_then(|v| v.split_once('（')) {
                    Some((label, url)) if url.starts_with("https://") => (label, Some(url)),
                    _ => (value, None),
                },
            };
            assert_eq!(row["license"], label, "{id}");
            assert_eq!(row["licenseUrl"], serde_json::json!(url), "{id}");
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
            "{ routeTypes(fromStationGroupId: 2200701, toStationGroupId: 1130210, viaLineId: 22007) { trainTypes { groupId lines { id } } } connectedRoutes(fromStationGroupId: 1130210, toStationGroupId: 2200701) { legs { recommendedGroupId trainTypes { groupId } } } }",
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
