//! 公開スキーマの Query リゾルバ。
//!
//! 各リゾルバは UseCase 層を呼び、返ってきた domain エンティティを
//! モデルへ変換してから GraphQL 型にする。モデルを経由するのは、
//! IPA や TTS セグメントの計算が use_case の DTO 側にあるため。

use async_graphql::{Context, Object, Result as GqlResult};
use stationapi::domain::entity::gtfs::TransportTypeFilter;
use stationapi::domain::route_search;
use stationapi::model;
use stationapi::use_case::dto::fields::Fields;
use stationapi::use_case::traits::query::QueryUseCase;

use super::enums::{ConnectedRouteSort, TrainRouteModel, TransportType as GqlTransportType};
use super::scalar::UInt32;
use super::types::*;
use crate::Interactor;

/// GraphQL の TransportType を UseCase のフィルタへ変換する。
///
/// gRPC 版は未指定を Rail (鉄道のみ) として扱うが、Worker 版は RailAndBus を
/// 既定とする。バスを含めた結果を既定で返したいため、意図的に挙動を変えている。
/// TransportTypeUnspecified が明示された場合も同じ扱いにする。
///
/// 種別を指定しない座標検索は、鉄道を先・バスを後に並べたうえで距離順に返す。
fn to_filter(value: Option<GqlTransportType>) -> TransportTypeFilter {
    match value {
        Some(GqlTransportType::Rail) => TransportTypeFilter::Rail,
        Some(GqlTransportType::Bus) => TransportTypeFilter::Bus,
        _ => TransportTypeFilter::RailAndBus,
    }
}

/// GraphQL の Int は 32bit 符号付きなので負値が渡りうる。
/// `as u32` で丸めると -1 が 4294967295 になり、上限件数を引き出せてしまう。
fn to_limit(value: Option<i32>) -> Result<Option<u32>, async_graphql::Error> {
    match value {
        None => Ok(None),
        Some(v) if v < 0 => Err(async_graphql::Error::new(
            "limit には 0 以上を指定してください",
        )),
        Some(v) => Ok(Some(v as u32)),
    }
}

/// 識別子も同様に負値を弾く。丸めると別のレコードを指しうるため。
fn to_id(value: i32, name: &str) -> Result<u32, async_graphql::Error> {
    if value < 0 {
        return Err(async_graphql::Error::new(format!(
            "{name} には 0 以上を指定してください"
        )));
    }
    Ok(value as u32)
}

fn to_opt_id(value: Option<i32>, name: &str) -> Result<Option<u32>, async_graphql::Error> {
    value.map(|v| to_id(v, name)).transpose()
}

/// 乗換経路の区間の指定を検証して変換する。区間の端は `fromStationId` /
/// `toStationId` と一致しなければならない (食い違うと、どちらが正しいか決められない)。
fn route_legs(
    legs: Vec<RouteLegInput>,
    from_station_id: u32,
    to_station_id: u32,
) -> Result<Vec<model::RouteLegRequest>, async_graphql::Error> {
    // connectedRoutes は乗車 MAX_RIDES 本までしか返さない。区間ごとに駅の取得と
    // 推定・付帯情報の付与が走るので、それを超える指定は変換する前に断る
    if legs.len() > route_search::MAX_RIDES {
        return Err(async_graphql::Error::new(format!(
            "legs は {} 区間までにしてください",
            route_search::MAX_RIDES
        )));
    }
    let legs: Vec<model::RouteLegRequest> = legs
        .into_iter()
        .map(|leg| {
            Ok(model::RouteLegRequest {
                line_group_id: to_id(leg.line_group_id, "legs.lineGroupId")?,
                from_station_id: to_id(leg.from_station_id, "legs.fromStationId")?,
                to_station_id: to_id(leg.to_station_id, "legs.toStationId")?,
            })
        })
        .collect::<Result<_, async_graphql::Error>>()?;
    let (Some(first), Some(last)) = (legs.first(), legs.last()) else {
        return Err(async_graphql::Error::new(
            "legs には 1 つ以上の区間を指定してください",
        ));
    };
    if first.from_station_id != from_station_id || last.to_station_id != to_station_id {
        return Err(async_graphql::Error::new(
            "legs の最初の乗車駅と最後の降車駅は fromStationId と toStationId に一致させてください",
        ));
    }
    Ok(legs)
}

fn collect_fields(field: async_graphql::SelectionField<'_>, fields: &mut Fields) {
    for child in field.selection_set() {
        collect_fields(child, fields.include(child.name()));
    }
}

#[cfg(test)]
pub(super) struct FullFields;

fn use_case(ctx: &Context<'_>) -> Interactor {
    let mut interactor = ctx.data_unchecked::<Interactor>().clone();
    #[cfg(test)]
    if ctx.data_opt::<FullFields>().is_some() {
        return interactor;
    }
    let root = ctx.field();
    let mut fields = Fields::EMPTY;
    collect_fields(root, &mut fields);
    interactor.station_fields = match root.name() {
        "connectedRoutes" => {
            let mut stations = Fields::EMPTY;
            for legs in root.selection_set().filter(|f| f.name() == "legs") {
                for field in legs
                    .selection_set()
                    .filter(|f| matches!(f.name(), "fromStation" | "toStation"))
                {
                    collect_fields(field, &mut stations);
                }
            }
            stations
        }
        "trainRoute" => {
            let mut station = fields.child("segments").child("station").clone();
            // 速度プロファイルは通過駅のある路線の種別を参照する。
            station.include("trainType");
            station
        }
        _ => fields.clone(),
    };
    interactor.fields = fields;
    interactor
}

/// domain エンティティ列を GraphQL の Station 列へ変換する
fn stations_to_gql(
    stations: Vec<stationapi::domain::entity::station::Station>,
    fields: &Fields,
) -> Vec<Station> {
    stations
        .into_iter()
        .map(|s| Station::from(model::Station::project(s, fields)))
        .collect()
}

pub struct QueryRoot;

#[Object(name = "Query")]
impl QueryRoot {
    async fn bus_data_licenses(&self) -> &'static [BusDataLicense] {
        BUS_DATA_LICENSES
    }

    async fn station(
        &self,
        ctx: &Context<'_>,
        id: i32,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Option<Station>> {
        let interactor = use_case(ctx);
        let found = interactor
            .find_station_by_id(to_id(id, "id")?, to_filter(transport_type))
            .await?;
        Ok(found.map(|s| Station::from(model::Station::project(s, &interactor.fields))))
    }

    async fn stations(
        &self,
        ctx: &Context<'_>,
        ids: Vec<i32>,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let ids: Vec<u32> = ids
            .into_iter()
            .map(|v| to_id(v, "ids"))
            .collect::<Result<_, _>>()?;
        let found = interactor
            .get_stations_by_id_vec(&ids, to_filter(transport_type))
            .await?;
        Ok(stations_to_gql(found, &interactor.fields))
    }

    async fn nearby_bus_stops(
        &self,
        ctx: &Context<'_>,
        latitude: f64,
        longitude: f64,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let stops = interactor.get_nearby_bus_stops(latitude, longitude).await?;
        Ok(stations_to_gql(stops, &interactor.fields))
    }

    async fn stations_nearby(
        &self,
        ctx: &Context<'_>,
        latitude: f64,
        longitude: f64,
        limit: Option<i32>,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let found = interactor
            .get_stations_by_coordinates(
                latitude,
                longitude,
                to_limit(limit)?,
                to_filter(transport_type),
            )
            .await?;
        Ok(stations_to_gql(found, &interactor.fields))
    }

    async fn stations_by_name(
        &self,
        ctx: &Context<'_>,
        name: String,
        limit: Option<i32>,
        from_station_group_id: Option<i32>,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let found = interactor
            .get_stations_by_name(
                name,
                to_limit(limit)?,
                from_station_group_id.map(|v| v as u32),
                to_filter(transport_type),
            )
            .await?;
        Ok(stations_to_gql(found, &interactor.fields))
    }

    async fn station_group_stations(
        &self,
        ctx: &Context<'_>,
        group_id: i32,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let found = interactor
            .get_stations_by_group_id(to_id(group_id, "groupId")?, to_filter(transport_type))
            .await?;
        Ok(stations_to_gql(found, &interactor.fields))
    }

    async fn line_group_stations(
        &self,
        ctx: &Context<'_>,
        line_group_id: i32,
        // NOTE: 公開スキーマにはあるが UseCase 側に対応する引数が無い
        #[graphql(name = "directionId")] _direction_id: Option<i32>,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let found = interactor
            .get_stations_by_line_group_id(
                to_id(line_group_id, "lineGroupId")?,
                to_filter(transport_type),
            )
            .await?;
        Ok(stations_to_gql(found, &interactor.fields))
    }

    async fn line(&self, ctx: &Context<'_>, line_id: i32) -> GqlResult<Option<Line>> {
        let interactor = use_case(ctx);
        let found = interactor
            .find_line_by_id(to_id(line_id, "lineId")?)
            .await?;
        Ok(found.map(|l| Line::from(model::Line::project(l, &interactor.fields))))
    }

    async fn lines(&self, ctx: &Context<'_>, line_ids: Vec<i32>) -> GqlResult<Vec<Line>> {
        let interactor = use_case(ctx);
        let ids: Vec<u32> = line_ids
            .into_iter()
            .map(|v| to_id(v, "lineIds"))
            .collect::<Result<_, _>>()?;
        let found = interactor.get_lines_by_id_vec(&ids).await?;
        Ok(found
            .into_iter()
            .map(|l| Line::from(model::Line::project(l, &interactor.fields)))
            .collect())
    }

    async fn lines_by_name(
        &self,
        ctx: &Context<'_>,
        name: String,
        limit: Option<i32>,
    ) -> GqlResult<Vec<Line>> {
        let interactor = use_case(ctx);
        let found = interactor
            .get_lines_by_name(name, limit.map(|v| v as u32))
            .await?;
        Ok(found
            .into_iter()
            .map(|l| Line::from(model::Line::project(l, &interactor.fields)))
            .collect())
    }

    async fn line_stations(
        &self,
        ctx: &Context<'_>,
        line_id: i32,
        station_id: Option<i32>,
        direction_id: Option<i32>,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let found = interactor
            .get_stations_by_line_id(
                to_id(line_id, "lineId")?,
                to_opt_id(station_id, "stationId")?,
                to_opt_id(direction_id, "directionId")?,
                to_filter(transport_type),
            )
            .await?;
        Ok(stations_to_gql(found, &interactor.fields))
    }

    async fn line_list_stations(
        &self,
        ctx: &Context<'_>,
        line_ids: Vec<i32>,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let ids: Vec<u32> = line_ids
            .into_iter()
            .map(|v| to_id(v, "lineIds"))
            .collect::<Result<_, _>>()?;
        let found = interactor
            .get_stations_by_line_id_vec(&ids, to_filter(transport_type))
            .await?;
        Ok(stations_to_gql(found, &interactor.fields))
    }

    async fn line_group_list_stations(
        &self,
        ctx: &Context<'_>,
        line_group_ids: Vec<i32>,
        transport_type: Option<GqlTransportType>,
    ) -> GqlResult<Vec<Station>> {
        let interactor = use_case(ctx);
        let ids: Vec<u32> = line_group_ids
            .into_iter()
            .map(|v| to_id(v, "lineGroupIds"))
            .collect::<Result<_, _>>()?;
        let found = interactor
            .get_stations_by_line_group_id_vec(&ids, to_filter(transport_type))
            .await?;
        Ok(stations_to_gql(found, &interactor.fields))
    }

    async fn station_train_types(
        &self,
        ctx: &Context<'_>,
        station_id: i32,
    ) -> GqlResult<Vec<TrainType>> {
        let interactor = use_case(ctx);
        let found = interactor
            .get_train_types_by_station_id(to_id(station_id, "stationId")?)
            .await?;
        Ok(found
            .into_iter()
            .map(|t| TrainType::from(model::TrainType::project(t, &interactor.fields)))
            .collect())
    }

    async fn routes(
        &self,
        ctx: &Context<'_>,
        from_station_group_id: i32,
        to_station_group_id: i32,
        via_line_id: Option<i32>,
        // NOTE: ページングは未対応。公開スキーマに合わせて引数だけ受ける
        #[graphql(name = "pageSize")] _page_size: Option<i32>,
        #[graphql(name = "pageToken")] _page_token: Option<String>,
    ) -> GqlResult<RoutePage> {
        let interactor = use_case(ctx);
        let from = to_id(from_station_group_id, "fromStationGroupId")?;
        let to = to_id(to_station_group_id, "toStationGroupId")?;
        let via = to_opt_id(via_line_id, "viaLineId")?;
        let found = if interactor.fields.has("routes") {
            interactor.get_routes(from, to, via).await?
        } else {
            vec![]
        };
        Ok(RoutePage {
            routes: Some(found.into_iter().map(Into::into).collect()),
            next_page_token: Some(String::new()),
        })
    }

    async fn route_types(
        &self,
        ctx: &Context<'_>,
        from_station_group_id: i32,
        to_station_group_id: i32,
        via_line_id: Option<i32>,
        #[graphql(name = "pageSize")] _page_size: Option<i32>,
        #[graphql(name = "pageToken")] _page_token: Option<String>,
    ) -> GqlResult<RouteTypePage> {
        let interactor = use_case(ctx);
        let from = to_id(from_station_group_id, "fromStationGroupId")?;
        let to = to_id(to_station_group_id, "toStationGroupId")?;
        let via = to_opt_id(via_line_id, "viaLineId")?;
        let found = if interactor.fields.has("trainTypes") {
            interactor.get_train_types(from, to, via).await?
        } else {
            vec![]
        };
        Ok(RouteTypePage {
            train_types: Some(
                found
                    .into_iter()
                    .map(|t| {
                        TrainType::from(model::TrainType::project(
                            t,
                            interactor.fields.child("trainTypes"),
                        ))
                    })
                    .collect(),
            ),
            next_page_token: Some(String::new()),
        })
    }

    async fn connected_routes(
        &self,
        ctx: &Context<'_>,
        from_station_group_id: i32,
        to_station_group_id: i32,
        via_line_id: Option<i32>,
        sort_by: Option<ConnectedRouteSort>,
    ) -> GqlResult<Vec<ConnectedRoute>> {
        let interactor = use_case(ctx);
        let found = interactor
            .get_connected_routes(
                to_id(from_station_group_id, "fromStationGroupId")?,
                to_id(to_station_group_id, "toStationGroupId")?,
                to_opt_id(via_line_id, "viaLineId")?,
                sort_by.map(Into::into).unwrap_or_default(),
            )
            .await?;
        Ok(found.into_iter().map(Into::into).collect())
    }

    async fn estimate_arrival_times(
        &self,
        ctx: &Context<'_>,
        from_station_id: i32,
        to_station_id: i32,
        via_line_ids: Option<Vec<i32>>,
        direction_id: Option<i32>,
        legs: Option<Vec<RouteLegInput>>,
    ) -> GqlResult<EstimatedArrivalPage> {
        let interactor = use_case(ctx);
        // 乗換経路: 区間をつないだ 1 本の経路を、出発駅からの累積で返す。
        // 経路は legs で決まるので、経路を絞る viaLineIds / directionId とは併用しない
        if let Some(legs) = legs {
            if via_line_ids.is_some_and(|ids| !ids.is_empty()) || direction_id.is_some() {
                return Err(async_graphql::Error::new(
                    "legs を指定するときは viaLineIds と directionId を指定しないでください",
                ));
            }
            let legs = route_legs(
                legs,
                to_id(from_station_id, "fromStationId")?,
                to_id(to_station_id, "toStationId")?,
            )?;
            let stops = interactor
                .estimate_connected_route_arrival_times(&legs)
                .await?;
            return Ok(EstimatedArrivalPage {
                routes: Some(vec![EstimatedArrivalRoute {
                    // 系統をまたぐので 1 つの系統 ID では表せない
                    id: None,
                    stops: interactor.fields.child("routes").has("stops").then(|| {
                        stops
                            .iter()
                            .map(|stop| EstimatedArrivalStop {
                                station_id: Some(stop.station_cd),
                                station_group_id: Some(UInt32(stop.station_g_cd as u32)),
                                cumulative_minutes: Some(stop.cumulative_minutes),
                                stops_here: Some(stop.stops_here),
                                departure_cumulative_minutes: Some(
                                    stop.departure_cumulative_minutes,
                                ),
                            })
                            .collect()
                    }),
                }]),
            });
        }

        let via: Vec<u32> = via_line_ids
            .unwrap_or_default()
            .into_iter()
            .map(|v| to_id(v, "viaLineIds"))
            .collect::<Result<_, _>>()?;
        let stops = interactor
            .estimate_route_arrival_times(
                to_id(from_station_id, "fromStationId")?,
                to_id(to_station_id, "toStationId")?,
                &via,
                to_opt_id(direction_id, "directionId")?,
            )
            .await?;

        // presentation 層と同じ畳み込み: line_group_cd が連続する区間を 1 ルートにまとめる
        let mut routes: Vec<EstimatedArrivalRoute> = Vec::new();
        let include_stops = interactor.fields.child("routes").has("stops");
        for stop in &stops {
            let gql_stop = || EstimatedArrivalStop {
                station_id: Some(stop.station_cd),
                station_group_id: Some(UInt32(stop.station_g_cd as u32)),
                cumulative_minutes: Some(stop.cumulative_minutes),
                stops_here: Some(stop.stops_here),
                departure_cumulative_minutes: Some(stop.departure_cumulative_minutes),
            };
            let route_id = stop.line_group_cd.unwrap_or(0);
            let merge = stop.line_group_cd.is_some()
                && routes.last().is_some_and(|r| r.id == Some(route_id));

            if merge {
                if let Some(last) = routes.last_mut() {
                    if let Some(list) = last.stops.as_mut() {
                        if include_stops {
                            list.push(gql_stop());
                        }
                    }
                }
            } else {
                routes.push(EstimatedArrivalRoute {
                    id: Some(route_id),
                    stops: Some(if include_stops {
                        vec![gql_stop()]
                    } else {
                        vec![]
                    }),
                });
            }
        }
        Ok(EstimatedArrivalPage {
            routes: Some(routes),
        })
    }

    async fn train_route(
        &self,
        ctx: &Context<'_>,
        from_station_id: i32,
        to_station_id: i32,
        line_group_id: Option<i32>,
        legs: Option<Vec<RouteLegInput>>,
        model: Option<TrainRouteModel>,
    ) -> GqlResult<TrainRouteResponse> {
        let interactor = use_case(ctx);
        let route_model = model.map(Into::into).unwrap_or_default();
        // 乗換経路: 区間ごとの走行区間を順につなげる。系統は区間ごとに決まるので
        // lineGroupId とは併用しない
        if let Some(legs) = legs {
            if line_group_id.is_some() {
                return Err(async_graphql::Error::new(
                    "legs を指定するときは lineGroupId を指定しないでください",
                ));
            }
            let legs = route_legs(
                legs,
                to_id(from_station_id, "fromStationId")?,
                to_id(to_station_id, "toStationId")?,
            )?;
            let segments = interactor
                .get_connected_train_route(&legs, route_model)
                .await?;
            return Ok(TrainRouteResponse {
                segments: Some(segments.into_iter().map(Into::into).collect()),
            });
        }
        let segments = interactor
            .get_train_route(
                to_id(from_station_id, "fromStationId")?,
                to_id(to_station_id, "toStationId")?,
                to_opt_id(line_group_id, "lineGroupId")?,
                route_model,
            )
            .await?;
        Ok(TrainRouteResponse {
            segments: Some(segments.into_iter().map(Into::into).collect()),
        })
    }
}
