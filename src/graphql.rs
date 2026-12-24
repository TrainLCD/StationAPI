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
