use crate::use_case::dto::fields::Fields;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Maximum distance in meters to search for nearby bus stops from a rail station
const NEARBY_BUS_STOP_RADIUS_METERS: f64 = 300.0;
const NEARBY_RAIL_STATION_RADIUS_METERS: f64 = 300.0;

/// Check if a station's transport type matches the filter
fn matches_transport_filter(station_type: TransportType, filter: TransportTypeFilter) -> bool {
    match filter {
        TransportTypeFilter::Rail => station_type == TransportType::Rail,
        TransportTypeFilter::Bus => station_type == TransportType::Bus,
        TransportTypeFilter::RailAndBus => true,
    }
}

/// Convert TransportTypeFilter to Option<TransportType> for repository queries
fn filter_to_db_type(filter: TransportTypeFilter) -> Option<TransportType> {
    match filter {
        TransportTypeFilter::Rail => Some(TransportType::Rail),
        TransportTypeFilter::Bus => Some(TransportType::Bus),
        TransportTypeFilter::RailAndBus => None, // No filter - return all
    }
}

use crate::{
    domain::{
        arrival_estimation::{
            estimate_arrival_minutes_with_track, is_circular_route, is_stop, select_circular_arc,
            track_distance_key, EstimatedStop, EstimationParams, TrackDistances,
        },
        entity::{
            company::Company,
            gtfs::{TransportType, TransportTypeFilter},
            line::Line,
            line_symbol::LineSymbol,
            station::Station,
            station_number::StationNumber,
            train_type::TrainType,
        },
        legacy_speed_table::legacy_segment_speed_override_kmh,
        normalize::normalize_for_search,
        repository::{
            company_repository::CompanyRepository, line_repository::LineRepository,
            station_repository::StationRepository, train_type_repository::TrainTypeRepository,
        },
        route_search::{self, JourneySort},
        service_rules,
    },
    model::{self, ConnectedRoute, Route},
    use_case::{
        dto::simulation::resolve_speed_profile, error::UseCaseError, traits::query::QueryUseCase,
    },
};
use async_trait::async_trait;

/// 同じ駅でも種別変更の前後は別の SST 行。駅 ID だけで引くと片側の種別を失う。
struct StationTrainTypes<'a> {
    by_row: HashMap<i32, &'a TrainType>,
    by_station: HashMap<i32, &'a TrainType>,
}

impl<'a> StationTrainTypes<'a> {
    fn new(types: &'a [TrainType]) -> Self {
        Self {
            by_row: types
                .iter()
                .filter_map(|tt| tt.id.map(|id| (id, tt)))
                .collect(),
            by_station: types
                .iter()
                .filter_map(|tt| tt.station_cd.map(|id| (id, tt)))
                .collect(),
        }
    }

    fn get(&self, station: &Station) -> Option<&'a TrainType> {
        match station.sst_id {
            // 通過行などが取得対象外なら、同じ駅の別の停車行へ置き換えない。
            Some(id) => self.by_row.get(&id),
            None => self.by_station.get(&station.station_cd),
        }
        .copied()
    }
}

#[derive(Clone)]
pub struct QueryInteractor<SR, LR, TR, CR> {
    pub fields: Fields,
    pub station_fields: Fields,
    pub station_repository: SR,
    pub line_repository: LR,
    pub train_type_repository: TR,
    pub company_repository: CR,
}

#[async_trait]
impl<SR, LR, TR, CR> QueryUseCase for QueryInteractor<SR, LR, TR, CR>
where
    SR: StationRepository,
    LR: LineRepository,
    TR: TrainTypeRepository,
    CR: CompanyRepository,
{
    async fn find_station_by_id(
        &self,
        station_id: u32,
        transport_type: TransportTypeFilter,
    ) -> Result<Option<Station>, UseCaseError> {
        let Some(station) = self.station_repository.find_by_id(station_id).await? else {
            return Ok(None);
        };
        // Filter by transport_type
        if !matches_transport_filter(station.transport_type, transport_type) {
            return Ok(None);
        }
        let stations = self
            .update_station_vec_with_attributes(vec![station], None, transport_type, true)
            .await?;

        Ok(stations.into_iter().next())
    }
    async fn get_stations_by_id_vec(
        &self,
        station_ids: &[u32],
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        let mut stations = self
            .enriched_stations_by_id_vec(station_ids, transport_type)
            .await?;
        self.add_nearby_rail_transfers(&mut stations, transport_type)
            .await?;
        // 並びは指定された ID の順 (repository がそう返し、付帯情報の付与も
        // 並びを変えない)。ディープリンクで経路の駅を ID の順に渡すクライアントは、
        // その順で隣り合う組の線路の長さを乗車距離に使う
        self.attach_track_distances(&mut stations).await?;

        Ok(stations)
    }
    async fn get_stations_by_group_id(
        &self,
        station_group_id: u32,
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations = self
            .station_repository
            .get_by_station_group_id(station_group_id)
            .await?;

        // Filter by transport_type
        let stations: Vec<Station> = stations
            .into_iter()
            .filter(|s| matches_transport_filter(s.transport_type, transport_type))
            .collect();

        let stations = self
            .update_station_vec_with_attributes(
                stations,
                Some(station_group_id),
                transport_type,
                false,
            )
            .await?;

        Ok(stations)
    }
    async fn get_stations_by_group_id_vec(
        &self,
        station_group_id_vec: &[u32],
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations = self
            .station_repository
            .get_by_station_group_id_vec(station_group_id_vec)
            .await?;

        Ok(stations)
    }
    async fn get_lines_by_station_group_id_vec(
        &self,
        station_group_id_vec: &[u32],
    ) -> Result<Vec<Line>, UseCaseError> {
        let lines = self
            .line_repository
            .get_by_station_group_id_vec(station_group_id_vec)
            .await?;

        Ok(lines)
    }
    async fn get_nearby_bus_stops(
        &self,
        latitude: f64,
        longitude: f64,
    ) -> Result<Vec<Station>, UseCaseError> {
        let hits = self
            .get_bus_stops_near_stations(
                &[(0, latitude, longitude)],
                u32::MAX,
                NEARBY_BUS_STOP_RADIUS_METERS,
            )
            .await?;
        let stops = hits.into_iter().map(|(_, stop)| stop).collect();
        self.update_station_vec_with_attributes(stops, None, TransportTypeFilter::Bus, true)
            .await
    }

    async fn get_stations_by_coordinates(
        &self,
        latitude: f64,
        longitude: f64,
        limit: Option<u32>,
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations = self
            .station_repository
            .get_by_coordinates(
                latitude,
                longitude,
                limit,
                filter_to_db_type(transport_type),
            )
            .await?;

        let stations = self
            .update_station_vec_with_attributes(stations, None, transport_type, true)
            .await?;

        Ok(stations)
    }
    async fn get_stations_by_line_id(
        &self,
        line_id: u32,
        station_id: Option<u32>,
        direction_id: Option<u32>,
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations = self
            .station_repository
            .get_by_line_id(line_id, station_id, direction_id)
            .await?;

        // 系統を選べた路線では、全駅がその系統の停車駅として返る (sst_id あり)。
        // stationId が無くても系統は選ばれているので、その種別を付ける。付けないと
        // クライアントは trainRoute に渡す lineGroupId を得られない。
        // 系統を選べない路線では種別の無い全駅が返るので、種別は付けない
        let line_group_id = match station_id {
            Some(station_id) => stations
                .iter()
                .find(|sta| sta.station_cd == station_id as i32)
                .and_then(|sta| sta.line_group_cd),
            None => stations
                .first()
                .filter(|sta| sta.sst_id.is_some())
                .and_then(|sta| sta.line_group_cd),
        };

        let mut stations = self
            .update_station_vec_with_attributes(
                stations,
                line_group_id.map(|id| id as u32),
                transport_type,
                false,
            )
            .await?;
        self.add_nearby_rail_transfers(&mut stations, transport_type)
            .await?;
        self.attach_track_distances(&mut stations).await?;

        Ok(stations)
    }
    async fn get_stations_by_line_id_vec(
        &self,
        line_ids: &[u32],
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        if !self.station_requires_group_lookup() {
            let mut seen = HashSet::new();
            let unique_ids: Vec<_> = line_ids
                .iter()
                .copied()
                .filter(|id| seen.insert(*id))
                .collect();
            let mut stations = self
                .station_repository
                .get_by_line_id_vec(&unique_ids)
                .await?;
            stations
                .retain(|station| matches_transport_filter(station.transport_type, transport_type));
            return self
                .update_station_vec_with_attributes(stations, None, transport_type, true)
                .await;
        }
        // Fetch all stations at station groups matching the requested line IDs.
        // This returns a superset that includes stations on other lines at the same
        // physical locations, eliminating the need for a separate group station query.
        let all_group_stations = self
            .station_repository
            .get_by_line_id_vec_with_group_stations(line_ids)
            .await?;

        // Build input order map for sorting main stations by requested line_id order.
        // Preserve first-occurrence order for duplicate line IDs.
        let mut line_id_order: std::collections::HashMap<i32, usize> =
            std::collections::HashMap::new();
        for (i, &id) in line_ids.iter().enumerate() {
            line_id_order.entry(id as i32).or_insert(i);
        }

        // Filter for main stations: only those on requested lines + matching transport type
        let mut stations: Vec<Station> = all_group_stations
            .iter()
            .filter(|s| {
                line_id_order.contains_key(&s.line_cd)
                    && matches_transport_filter(s.transport_type, transport_type)
            })
            .cloned()
            .collect();

        // Sort by input line_id order, then by e_sort, station_cd.
        stations.sort_by(|a, b| {
            let order_a = line_id_order.get(&a.line_cd).copied().unwrap_or(usize::MAX);
            let order_b = line_id_order.get(&b.line_cd).copied().unwrap_or(usize::MAX);
            order_a
                .cmp(&order_b)
                .then(a.e_sort.cmp(&b.e_sort))
                .then(a.station_cd.cmp(&b.station_cd))
        });

        let stations = self
            .update_station_vec_with_attributes_inner(
                stations,
                None,
                transport_type,
                true,
                Some(all_group_stations),
            )
            .await?;

        Ok(stations)
    }
    async fn get_stations_by_name(
        &self,
        station_name: String,
        limit: Option<u32>,
        from_station_group_id: Option<u32>,
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations = self
            .station_repository
            .get_by_name(
                station_name,
                limit,
                from_station_group_id,
                filter_to_db_type(transport_type),
            )
            .await?;

        let stations = self
            .update_station_vec_with_attributes(stations, None, transport_type, true)
            .await?;

        Ok(stations)
    }
    async fn find_company_by_id_vec(
        &self,
        company_id_vec: &[u32],
    ) -> Result<Vec<Company>, UseCaseError> {
        let companies = self
            .company_repository
            .find_by_id_vec(company_id_vec)
            .await?;

        Ok(companies)
    }
    async fn get_lines_by_station_group_id(
        &self,
        station_group_id: u32,
    ) -> Result<Vec<Line>, UseCaseError> {
        let lines = self
            .line_repository
            .get_by_station_group_id(station_group_id)
            .await?;

        Ok(lines)
    }
    async fn get_stations_by_line_group_id(
        &self,
        line_group_id: u32,
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations = self
            .station_repository
            .get_by_line_group_id(line_group_id)
            .await?;

        let mut stations = self
            .update_station_vec_with_attributes(
                stations,
                Some(line_group_id),
                transport_type,
                false,
            )
            .await?;
        self.add_nearby_rail_transfers(&mut stations, transport_type)
            .await?;
        self.attach_track_distances(&mut stations).await?;

        Ok(stations)
    }
    async fn get_stations_by_line_group_id_vec(
        &self,
        line_group_ids: &[u32],
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations = self
            .station_repository
            .get_by_line_group_id_vec(line_group_ids)
            .await?;

        let stations: Vec<Station> = stations
            .into_iter()
            .filter(|s| matches_transport_filter(s.transport_type, transport_type))
            .collect();

        // lines, companies, station_numbers等を付与（train_typeはNoneで空になる）
        // train_typeは後続のget_by_line_group_id_vecで取得するためここでは付けない
        let mut stations = self
            .update_station_vec_with_attributes(stations, None, transport_type, true)
            .await?;

        if !self.station_fields.has("trainType")
            && !self
                .station_fields
                .child("lines")
                .child("station")
                .has("trainType")
            && !self
                .station_fields
                .child("line")
                .child("station")
                .has("trainType")
        {
            return Ok(stations);
        }

        // 複数line_group_idの列車種別を一括取得してセット
        let train_types = self
            .train_type_repository
            .get_by_line_group_id_vec(line_group_ids)
            .await?;
        let train_type_map = StationTrainTypes::new(&train_types);

        for station in stations.iter_mut() {
            station.train_type = train_type_map.get(station).cloned().map(Box::new);
            if let Some(ref mut line) = station.line {
                if let Some(ref mut nested_station) = line.station {
                    nested_station.train_type = if nested_station.station_cd == station.station_cd {
                        station.train_type.clone()
                    } else {
                        train_type_map.get(nested_station).cloned().map(Box::new)
                    };
                }
            }
            for line in station.lines.iter_mut() {
                if let Some(ref mut nested_station) = line.station {
                    nested_station.train_type = if nested_station.station_cd == station.station_cd {
                        station.train_type.clone()
                    } else {
                        train_type_map.get(nested_station).cloned().map(Box::new)
                    };
                }
            }
        }

        Ok(stations)
    }
    fn get_station_numbers(&self, station: &Station) -> Vec<StationNumber> {
        let line_symbols_raw = [
            &station.line_symbol1,
            &station.line_symbol2,
            &station.line_symbol3,
            &station.line_symbol4,
        ];

        let line_symbol_colors_raw: [&str; 4] = [
            station.line_symbol1_color.as_deref().unwrap_or_default(),
            station.line_symbol2_color.as_deref().unwrap_or_default(),
            station.line_symbol3_color.as_deref().unwrap_or_default(),
            station.line_symbol4_color.as_deref().unwrap_or_default(),
        ];

        let station_numbers_raw = [
            station.station_number1.as_deref().unwrap_or_default(),
            station.station_number2.as_deref().unwrap_or_default(),
            station.station_number3.as_deref().unwrap_or_default(),
            station.station_number4.as_deref().unwrap_or_default(),
        ];

        let line_symbols_shape_raw: [&str; 4] = [
            station.line_symbol1_shape.as_deref().unwrap_or_default(),
            station.line_symbol2_shape.as_deref().unwrap_or_default(),
            station.line_symbol3_shape.as_deref().unwrap_or_default(),
            station.line_symbol4_shape.as_deref().unwrap_or_default(),
        ];

        station_numbers_raw
            .into_iter()
            .enumerate()
            .filter_map(|(index, station_number)| {
                let sym_color = line_symbol_colors_raw[index];
                let sym_shape = line_symbols_shape_raw[index];

                if station_number.is_empty() {
                    return None;
                }

                if let Some(sym) = line_symbols_raw[index] {
                    let station_number_string = format!("{sym}-{station_number}");

                    let station_number = StationNumber {
                        line_symbol: sym.to_string(),
                        line_symbol_color: sym_color.to_string(),
                        line_symbol_shape: sym_shape.to_string(),
                        station_number: station_number_string,
                    };
                    return Some(station_number);
                }
                let station_number = StationNumber {
                    line_symbol: "".to_string(),
                    line_symbol_color: sym_color.to_string(),
                    line_symbol_shape: sym_shape.to_string(),
                    station_number: station_number.to_string(),
                };
                Some(station_number)
            })
            .collect()
    }
    fn extract_line_from_station(&self, station: &Station) -> Line {
        Line {
            line_cd: station.line_cd,
            company_cd: station.company_cd.unwrap_or_default(),
            company: None,
            line_name: station.line_name.as_deref().unwrap_or_default().to_string(),
            line_name_k: station
                .line_name_k
                .as_deref()
                .unwrap_or_default()
                .to_string(),
            line_name_h: station
                .line_name_h
                .as_deref()
                .unwrap_or_default()
                .to_string(),
            line_name_r: station.line_name_r.clone(),
            line_name_zh: station.line_name_zh.clone(),
            line_name_ko: station.line_name_ko.clone(),
            line_color_c: station.line_color_c.clone(),
            line_type: station.line_type,
            line_symbols: vec![],
            line_symbol1: station.line_symbol1.clone(),
            line_symbol2: station.line_symbol2.clone(),
            line_symbol3: station.line_symbol3.clone(),
            line_symbol4: station.line_symbol4.clone(),
            line_symbol1_color: station.line_symbol1_color.clone(),
            line_symbol2_color: station.line_symbol2_color.clone(),
            line_symbol3_color: station.line_symbol3_color.clone(),
            line_symbol4_color: station.line_symbol4_color.clone(),
            line_symbol1_shape: station.line_symbol1_shape.clone(),
            line_symbol2_shape: station.line_symbol2_shape.clone(),
            line_symbol3_shape: station.line_symbol3_shape.clone(),
            line_symbol4_shape: station.line_symbol4_shape.clone(),
            e_status: 0,
            e_sort: 0,
            station: None,
            train_type: None,
            line_group_cd: None,
            station_cd: Some(station.station_cd),
            station_g_cd: Some(station.station_g_cd),
            average_distance: station.average_distance,
            type_cd: station.type_cd,
            transport_type: station.transport_type,
        }
    }
    fn get_line_symbols(&self, line: &Line) -> Vec<LineSymbol> {
        let line_symbols_raw = [
            &line.line_symbol1,
            &line.line_symbol2,
            &line.line_symbol3,
            &line.line_symbol4,
        ];

        let line_symbol1_color = line
            .line_symbol1_color
            .as_ref()
            .or(line.line_color_c.as_ref());
        let line_symbol_colors_raw = [
            line_symbol1_color,
            line.line_symbol2_color.as_ref(),
            line.line_symbol3_color.as_ref(),
            line.line_symbol4_color.as_ref(),
        ];

        let line_symbols_shape_raw = [
            &line.line_symbol1_shape,
            &line.line_symbol2_shape,
            &line.line_symbol3_shape,
            &line.line_symbol4_shape,
        ];

        if line_symbols_raw.is_empty() {
            return vec![];
        }

        (0..line_symbols_raw.len())
            .filter_map(|index| {
                let symbol = line_symbols_raw[index].as_ref()?;
                let shape = line_symbols_shape_raw[index].as_ref()?;
                let color = line_symbol_colors_raw[index].cloned().unwrap_or_default();

                Some(LineSymbol {
                    symbol: symbol.to_string(),
                    color,
                    shape: shape.to_string(),
                })
            })
            .collect()
    }
    async fn get_train_types_by_station_id(
        &self,
        station_id: u32,
    ) -> Result<Vec<TrainType>, UseCaseError> {
        let mut train_types = self
            .train_type_repository
            .get_by_station_id(station_id)
            .await?;

        let type_fields = self.train_type_fields();
        if !type_fields.has("line") && !type_fields.has("lines") {
            return Ok(
                if self
                    .line_repository
                    .find_by_station_id(station_id)
                    .await?
                    .is_some()
                {
                    train_types
                } else {
                    vec![]
                },
            );
        }

        let train_type_ids = train_types
            .iter()
            .filter_map(|tt| tt.line_group_cd.map(|id| id as u32))
            .collect::<Vec<u32>>();

        let lines = self
            .line_repository
            .get_by_line_group_id_vec(&train_type_ids)
            .await?;

        let company_ids = lines
            .iter()
            .map(|l| l.company_cd as u32)
            .collect::<Vec<u32>>();

        let companies = self.company_repository.find_by_id_vec(&company_ids).await?;

        // Build HashMap for O(1) company lookup
        let company_map: std::collections::HashMap<i32, &Company> =
            companies.iter().map(|c| (c.company_cd, c)).collect();

        let line = self.line_repository.find_by_station_id(station_id).await?;
        let Some(mut line) = line else {
            return Ok(vec![]);
        };

        // Collect all unique (line_group_cd, line_cd) pairs and batch-fetch train types
        let tt_lookup_pairs: Vec<(u32, u32)> = train_types
            .iter()
            .filter_map(|tt| tt.line_group_cd.map(|lgc| lgc as u32))
            .flat_map(|lgc| {
                lines
                    .iter()
                    .filter(move |l| l.line_group_cd == Some(lgc as i32))
                    .map(move |l| (lgc, l.line_cd as u32))
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let tt_by_pair = self
            .train_type_repository
            .find_by_line_group_id_and_line_id_vec(&tt_lookup_pairs)
            .await?;

        for tt in train_types.iter_mut() {
            if let Some(line_group_cd) = tt.line_group_cd {
                let mut lines: Vec<Line> = lines
                    .iter()
                    .filter(|l| l.line_group_cd == Some(line_group_cd))
                    .cloned()
                    .collect::<Vec<Line>>();

                for line in lines.iter_mut() {
                    line.company = company_map
                        .get(&line.company_cd)
                        .copied()
                        .cloned()
                        .map(Box::new);
                    line.line_symbols = self.get_line_symbols(line);
                    line.train_type = tt_by_pair
                        .get(&(line_group_cd as u32, line.line_cd as u32))
                        .cloned()
                        .map(Box::new);
                }

                line.company = company_map
                    .get(&line.company_cd)
                    .copied()
                    .cloned()
                    .map(Box::new);
                line.line_symbols = self.get_line_symbols(&line);

                tt.lines = lines;
                tt.line = Some(Box::new(line.clone()));
            }
        }

        Ok(train_types)
    }

    async fn get_train_types_by_station_id_vec(
        &self,
        station_id_vec: &[u32],
        line_group_id: Option<u32>,
    ) -> Result<Vec<TrainType>, UseCaseError> {
        if line_group_id.is_none() {
            return Ok(vec![]);
        }
        let train_types = self
            .train_type_repository
            .get_types_by_station_id_vec(station_id_vec, line_group_id)
            .await?;

        Ok(train_types)
    }

    async fn get_routes(
        &self,
        from_station_id: u32,
        to_station_id: u32,
        via_line_id: Option<u32>,
    ) -> Result<Vec<Route>, UseCaseError> {
        let via_ids: Vec<u32> = via_line_id.into_iter().collect();
        let stops = self
            .station_repository
            .get_route_stops(from_station_id, to_station_id, &via_ids)
            .await?;

        let route_row_tree_map = self.build_route_tree_map(&stops);

        // 発着駅の両方を含まない経路候補はレスポンスに含まれないため、
        // 路線の取得やモデル変換を行う前にここで除外する
        let route_groups: Vec<(&i32, &Vec<&Station>)> = route_row_tree_map
            .iter()
            .filter(|(_, stops)| {
                let has_from = stops
                    .iter()
                    .any(|row| row.station_g_cd as u32 == from_station_id);
                let has_to = stops
                    .iter()
                    .any(|row| row.station_g_cd as u32 == to_station_id);
                has_from && has_to
            })
            .collect();

        let routes_fields = self.fields.child("routes");
        if !routes_fields.has("stops") {
            return Ok(route_groups
                .into_iter()
                .map(|(id, _)| Route {
                    id: *id as u32,
                    stops: vec![],
                })
                .collect());
        }
        let stop_fields = routes_fields.child("stops");
        // 経路候補ごとに個別クエリを発行せず、全line_group_cdの路線を一括取得する
        let line_group_id_vec: Vec<u32> = route_groups
            .iter()
            .flat_map(|(_, stops)| {
                stops
                    .iter()
                    .filter_map(|row| row.line_group_cd.map(|id| id as u32))
            })
            .collect::<HashSet<u32>>()
            .into_iter()
            .collect();

        let mut all_tt_lines = if stop_fields.has("trainType") {
            self.line_repository
                .get_by_line_group_id_vec_for_routes(&line_group_id_vec)
                .await?
        } else {
            vec![]
        };

        // Add line_symbols to all lines first
        for line in all_tt_lines.iter_mut() {
            line.line_symbols = self.get_line_symbols(line);
        }

        // line_group_cdごとにパーティションする。クエリはsst.id順で返すため、
        // グループ内の相対順序は単発取得した場合と変わらない
        let mut tt_lines_by_group: std::collections::HashMap<i32, Vec<&Line>> =
            std::collections::HashMap::new();
        for line in &all_tt_lines {
            if let Some(lgc) = line.line_group_cd {
                tt_lines_by_group.entry(lgc).or_default().push(line);
            }
        }

        let mut routes: Vec<Route> = Vec::with_capacity(route_groups.len());

        for (id, stops) in route_groups {
            let tt_lines: &[&Line] = stops
                .iter()
                .find_map(|row| row.line_group_cd)
                .and_then(|lgc| tt_lines_by_group.get(&lgc))
                .map(|lines| lines.as_slice())
                .unwrap_or(&[]);

            // Build HashMap for O(1) line lookup by line_cd instead of O(n) linear search
            let tt_line_map: std::collections::HashMap<i32, &Line> =
                tt_lines.iter().map(|line| (line.line_cd, *line)).collect();

            // Filter lines to only include those with matching line_group_cd
            // and remove duplicates by line_cd.
            // グループ内の停車駅はline_group_cdを共有するため、TrainTypeに
            // 埋め込むlinesは停車駅ごとではなくグループごとに一度だけ構築する
            let mut seen_line_cds = std::collections::HashSet::new();
            let group_filtered_lines: Vec<Line> = tt_lines
                .iter()
                .filter(|line| seen_line_cds.insert(line.line_cd))
                .map(|&line| line.clone())
                .collect();

            let stops = stops
                .iter()
                .map(|row| {
                    let extracted_line = self.extract_line_from_station(row);

                    if let Some(tt_line) = tt_line_map.get(&row.line_cd).copied() {
                        let train_type = match row.type_id.is_some() {
                            true => {
                                let filtered_lines = match row.line_group_cd.is_some() {
                                    true => group_filtered_lines.clone(),
                                    false => vec![],
                                };

                                Some(Box::new(TrainType {
                                    id: row.type_id,
                                    station_cd: Some(row.station_cd),
                                    type_cd: row.type_cd,
                                    line_group_cd: row.line_group_cd,
                                    pass: row.pass,
                                    type_name: row.type_name.clone().unwrap_or_default(),
                                    type_name_k: row.type_name_k.clone().unwrap_or_default(),
                                    type_name_r: row.type_name_r.clone(),
                                    type_name_zh: row.type_name_zh.clone(),
                                    type_name_ko: row.type_name_ko.clone(),
                                    color: row.color.clone().unwrap_or_default(),
                                    direction: row.direction,
                                    kind: row.kind,
                                    line: Some(Box::new(tt_line.clone())),
                                    lines: filtered_lines,
                                }))
                            }
                            false => None,
                        };

                        let stop = self.build_station_from_row(row, &extracted_line, train_type);

                        return model::Station::project(stop, stop_fields);
                    }

                    let stop = self.build_station_from_row(row, &extracted_line, None);

                    model::Station::project(stop, stop_fields)
                })
                .collect::<Vec<model::Station>>();

            routes.push(Route {
                id: *id as u32,
                stops,
            });
        }
        Ok(routes)
    }

    async fn get_train_types(
        &self,
        from_station_id: u32,
        to_station_id: u32,
        via_line_id: Option<u32>,
    ) -> Result<Vec<TrainType>, UseCaseError> {
        let via_ids: Vec<u32> = via_line_id.into_iter().collect();
        let stops = self
            .station_repository
            .get_route_stops(from_station_id, to_station_id, &via_ids)
            .await?;

        let line_group_id_vec: Vec<u32> = stops
            .iter()
            .filter_map(|stop| stop.line_group_cd.map(|id| id as u32))
            .collect::<HashSet<u32>>()
            .into_iter()
            .collect();

        let mut result: Vec<TrainType> = Vec::with_capacity(line_group_id_vec.len());

        let train_types = self
            .train_type_repository
            .get_by_line_group_id_vec(&line_group_id_vec)
            .await?;

        let type_fields = self.train_type_fields();
        let mut tt_lines = if type_fields.has("lines") || type_fields.has("line") {
            self.line_repository
                .get_by_line_group_id_vec(&line_group_id_vec)
                .await?
        } else {
            vec![]
        };

        // Add line_symbols to all lines first
        for line in tt_lines.iter_mut() {
            line.line_symbols = self.get_line_symbols(line);
        }

        // Pre-build a map from type_cd to TrainType for O(1) lookup
        // This clones only the TrainTypes needed for embedding in Lines
        let train_type_by_type_cd: std::collections::HashMap<i32, TrainType> = train_types
            .iter()
            .filter(|_| !tt_lines.is_empty())
            .filter_map(|tt| tt.type_cd.map(|cd| (cd, tt.clone())))
            .collect();

        let from_g_cd = from_station_id as i32;
        let to_g_cd = to_station_id as i32;

        // A via line selects groups but can omit one endpoint of a through service.
        // Use the full stop order for both directional permissions and deduplication.
        let full_stops_storage;
        let full_stops: &[Station] = if via_line_id.is_some() {
            full_stops_storage = self
                .station_repository
                .get_route_stops(from_station_id, to_station_id, &[])
                .await?;
            &full_stops_storage
        } else {
            &stops
        };

        let mut stops_by_line_group: std::collections::HashMap<i32, Vec<&Station>> =
            std::collections::HashMap::new();
        for stop in full_stops {
            if let Some(lgc) = stop.line_group_cd {
                stops_by_line_group.entry(lgc).or_default().push(stop);
            }
        }

        // Track seen line_group_cds to avoid duplicates
        let mut seen_line_group_cds = HashSet::new();
        // Track kind, stops, and the destination of directed bus patterns.
        // Two train types are redundant only when they share both the same `kind` and the
        // same stops across the segment. A local and a limited express that happen to stop
        // at the same stations have different kinds and are still distinct services, so
        // both are kept.
        let mut seen_segment_signatures = HashSet::new();

        for mut train_type in train_types {
            let Some(lgc) = train_type.line_group_cd else {
                continue;
            };
            if !seen_line_group_cds.insert(lgc) {
                continue;
            }
            let group_stops = stops_by_line_group.get(&lgc).map(Vec::as_slice);
            // Use the full pattern even when viaLineId selects only one side of
            // a through service. A wrong-way group must not win deduplication.
            let direction = service_rules::service_rule(train_type.type_cd, Some(lgc))
                .and_then(|rule| rule.service_direction);
            if let (Some(direction), Some(stops)) = (direction, group_stops) {
                let position = |group| {
                    stops
                        .iter()
                        .position(|s| s.station_g_cd == group && s.pass != Some(1))
                };
                // Preserve the group-level fallback for missing or identical endpoints.
                if position(from_g_cd)
                    .zip(position(to_g_cd))
                    .is_some_and(|(from, to)| from != to && !direction.allows(from < to))
                {
                    continue;
                }
            }
            let directed_bus = train_type.kind == Some(model::TrainTypeKind::BusRoute as i32)
                && matches!(
                    train_type
                        .direction
                        .and_then(|value| model::TrainDirection::try_from(value).ok()),
                    Some(model::TrainDirection::Inbound | model::TrainDirection::Outbound)
                );
            let (destination, signature) = if directed_bus {
                let Some(signature) = group_stops
                    .and_then(|stops| forward_bus_segment_signature(stops, from_g_cd, to_g_cd))
                else {
                    continue;
                };
                (Some(train_type.type_name.clone()), Some(signature))
            } else if let Some(segment) =
                group_stops.and_then(|stops| RouteSegment::between(stops, from_g_cd, to_g_cd))
            {
                // Check before deduplication so a restricted service cannot hide a usable one.
                if !segment.ride_allowed() {
                    continue;
                }
                (None, Some(segment.stop_signature()))
            } else {
                // Preserve the per-group fallback when an endpoint is missing.
                (None, None)
            };
            if let Some(signature) = signature {
                if !seen_segment_signatures.insert((train_type.kind, destination, signature)) {
                    continue;
                }
            }

            self.attach_train_type_lines(&mut train_type, &tt_lines, &train_type_by_type_cd);

            result.push(train_type);
        }
        Ok(result)
    }

    async fn get_train_route(
        &self,
        from_station_id: u32,
        to_station_id: u32,
        line_group_id: Option<u32>,
        route_model: model::TrainRouteModel,
    ) -> Result<Vec<model::TrainRouteSegment>, UseCaseError> {
        let line_group_id = line_group_id.ok_or_else(|| UseCaseError::NotFound {
            entity_type: "line group",
            entity_id: "unspecified".to_string(),
        })?;
        // 系統の停車駅は付帯情報を付ける前に取り、要求された区間へ切り詰めてから
        // 付帯情報を付ける。付帯情報の付与 (所属路線・事業者・種別・近傍バス路線)
        // は駅ごとに独立しているため、切り詰めてから付けても各駅の内容は変わらない。
        // 先に系統全体へ付けると、3 駅だけを要求されても 250 駅ぶんを組み立てる
        // ことになり、区間の長さに関係なく同じ費用が掛かっていた。
        let stations = self
            .station_repository
            .get_by_line_group_id(line_group_id)
            .await?;

        let from_idx = stations
            .iter()
            .position(|s| s.station_cd as u32 == from_station_id)
            .ok_or_else(|| UseCaseError::NotFound {
                entity_type: "station in route",
                entity_id: from_station_id.to_string(),
            })?;
        let to_idx = stations
            .iter()
            .position(|s| s.station_cd as u32 == to_station_id)
            .ok_or_else(|| UseCaseError::NotFound {
                entity_type: "station in route",
                entity_id: to_station_id.to_string(),
            })?;

        let sliced: Vec<Station> = if from_idx <= to_idx {
            stations[from_idx..=to_idx].to_vec()
        } else {
            let mut v = stations[to_idx..=from_idx].to_vec();
            v.reverse();
            v
        };
        // 推定は付帯情報を付ける前の駅列で行う (estimateArrivalTimes と同じ入力)
        let estimated = match route_model {
            model::TrainRouteModel::Legacy => None,
            model::TrainRouteModel::Estimated => {
                let group: Vec<&Station> = stations.iter().collect();
                let track = self.track_distances_of(&group).await?;
                estimate_train_route_slice(&sliced, &stations, &track)
            }
        };
        let mut segments = self.train_route_segments(sliced, line_group_id).await?;
        if let Some(estimated) = estimated {
            apply_estimated_model(&mut segments, &estimated)?;
        }
        Ok(segments)
    }

    async fn estimate_connected_route_arrival_times(
        &self,
        legs: &[model::RouteLegRequest],
    ) -> Result<Vec<EstimatedStop>, UseCaseError> {
        self.estimate_legs(legs, self.arrival_times_requested())
            .await
    }

    async fn get_connected_train_route(
        &self,
        legs: &[model::RouteLegRequest],
        route_model: model::TrainRouteModel,
    ) -> Result<Vec<model::TrainRouteSegment>, UseCaseError> {
        let group_of = self.validate_route_legs(legs).await?;
        let estimated_model = route_model == model::TrainRouteModel::Estimated;
        let mut segments = Vec::new();
        let mut has_bus = false;
        for leg in legs {
            let stations = self
                .station_repository
                .get_by_line_group_id(leg.line_group_id)
                .await?;
            // 区間は connectedRoutes が探した弧なので、環状線では継ぎ目を跨ぐ
            // 短い弧を取る (estimateArrivalTimes と同じ選び方)
            // 系統に無い乗降駅は駅グループで引き当てる (estimateArrivalTimes と同じ)
            let (from_group, to_group) =
                (group_of[&leg.from_station_id], group_of[&leg.to_station_id]);
            let sliced = slice_group_stations(
                stations,
                SegmentEndpoints {
                    from_station_cd: leg.from_station_id,
                    to_station_cd: leg.to_station_id,
                    groups: Some((from_group, to_group)),
                },
            )
            .ok_or_else(|| leg_not_found(leg))?;
            has_bus = has_bus || (estimated_model && sliced.iter().any(is_bus_station));
            // 区間ごとに別の列車なので、通過駅の有無や距離の起点も区間ごとに数える
            segments.extend(self.train_route_segments(sliced, leg.line_group_id).await?);
        }
        // 見込みは estimateArrivalTimes に同じ legs を渡したときと同じ値にする
        // (乗換の徒歩と待ち時間の見込みも含む)。バスは推定のモデルの対象外
        if estimated_model && !has_bus {
            let estimated = self.estimate_legs(legs, true).await?;
            apply_estimated_model(&mut segments, &estimated)?;
        }
        Ok(segments)
    }

    async fn find_line_by_id(&self, line_id: u32) -> Result<Option<Line>, UseCaseError> {
        let line = self.line_repository.find_by_id(line_id).await?;
        Ok(line)
    }

    async fn get_lines_by_id_vec(&self, line_ids: &[u32]) -> Result<Vec<Line>, UseCaseError> {
        let lines = self.line_repository.get_by_ids(line_ids).await?;
        Ok(lines)
    }

    async fn get_lines_by_name(
        &self,
        line_name: String,
        limit: Option<u32>,
    ) -> Result<Vec<Line>, UseCaseError> {
        let lines = self
            .line_repository
            .get_by_name(normalize_for_search(&line_name), limit)
            .await?;
        Ok(lines)
    }

    async fn get_connected_routes(
        &self,
        from_station_group_id: u32,
        to_station_group_id: u32,
        via_line_id: Option<u32>,
        sort: JourneySort,
    ) -> Result<Vec<ConnectedRoute>, UseCaseError> {
        if from_station_group_id == to_station_group_id {
            return Ok(vec![]);
        }

        let network = self.station_repository.get_route_network().await?;
        let mut journeys = network.search(
            from_station_group_id,
            to_station_group_id,
            via_line_id.map(|id| id as i32),
        );
        route_search::sort_journeys(&mut journeys, sort);
        if journeys.is_empty() {
            return Ok(vec![]);
        }
        // 探索は ID だけを扱うので、乗降駅と種別は経路が確定してからまとめて取得する
        let station_ids: Vec<u32> = journeys
            .iter()
            .flat_map(|journey| journey.legs.iter())
            .flat_map(|leg| [leg.station_cds.first(), leg.station_cds.last()])
            .flatten()
            .map(|&station_cd| station_cd as u32)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        // 乗降駅は stations クエリと同じ付帯情報を付ける。ID の並びは HashSet 由来で
        // 経路の順ではないため、線路の長さは付けない
        let stations: HashMap<i32, Station> = self
            .enriched_stations_by_id_vec(&station_ids, TransportTypeFilter::Rail)
            .await?
            .into_iter()
            .map(|station| (station.station_cd, station))
            .collect();

        // 区間ごとの「乗れる種別すべて」は routeTypes(乗車駅グループ, 降車駅グループ,
        // 降車駅の路線) そのもの。探索は停車駅が同じ並行種別 (各停・快速など) を
        // 1 つの経路にまとめるので、アプリが種別を選べるようにここで列挙し直す。
        // 同じ区間を複数の経路が使うので、組ごとに 1 回だけ引く
        let leg_fields = self.fields.child("legs");
        let type_fields = leg_fields.child("trainTypes");
        let mut leg_train_types: HashMap<(u32, u32, u32), Vec<model::TrainType>> = HashMap::new();
        for leg in journeys.iter().flat_map(|journey| journey.legs.iter()) {
            let (Some(&from_group), Some(&to_group), Some(to_station)) = (
                leg.station_group_ids.first(),
                leg.station_group_ids.last(),
                leg.station_cds.last().and_then(|cd| stations.get(cd)),
            ) else {
                continue;
            };
            let key = (from_group, to_group, to_station.line_cd as u32);
            if leg_train_types.contains_key(&key) {
                continue;
            }
            let train_types = self
                .get_train_types(key.0, key.1, Some(key.2))
                .await?
                .into_iter()
                .map(|t| model::TrainType::project(t, type_fields))
                .collect();
            leg_train_types.insert(key, train_types);
        }

        // routeTypes deduplicates equivalent services. Keep the actual evaluated
        // group available even when that presentation dedup omitted it.
        for leg in journeys.iter().flat_map(|journey| &journey.legs) {
            let Some(to_station) = leg.station_cds.last().and_then(|cd| stations.get(cd)) else {
                continue;
            };
            let key = (
                *leg.station_group_ids.first().unwrap(),
                *leg.station_group_ids.last().unwrap(),
                to_station.line_cd as u32,
            );
            let Some(types) = leg_train_types.get_mut(&key) else {
                continue;
            };
            if !types.iter().any(|tt| tt.group_id == leg.line_group_id) {
                if let Some(preferred) = self
                    .get_train_types_by_station_id(leg.station_cds[0] as u32)
                    .await?
                    .into_iter()
                    .find(|tt| tt.line_group_cd == Some(leg.line_group_id as i32))
                {
                    types.push(model::TrainType::project(preferred, type_fields));
                }
            }
        }

        let routes: Vec<_> = journeys
            .into_iter()
            .filter_map(|journey| {
                let legs = journey
                    .legs
                    .iter()
                    .map(|leg| {
                        let from_station = stations.get(leg.station_cds.first()?)?;
                        let to_station = stations.get(leg.station_cds.last()?)?;
                        let key = (
                            *leg.station_group_ids.first()?,
                            *leg.station_group_ids.last()?,
                            to_station.line_cd as u32,
                        );
                        if !leg_train_types
                            .get(&key)?
                            .iter()
                            .any(|tt| tt.group_id == leg.line_group_id)
                        {
                            return None;
                        }
                        Some(model::RouteLeg {
                            recommended_group_id: leg.line_group_id,
                            train_types: if leg_fields.has("trainTypes") {
                                leg_train_types.get(&key)?.clone()
                            } else {
                                vec![]
                            },
                            from_station: if leg_fields.has("fromStation") {
                                model::Station::project(
                                    from_station.clone(),
                                    leg_fields.child("fromStation"),
                                )
                            } else {
                                Default::default()
                            },
                            to_station: if leg_fields.has("toStation") {
                                model::Station::project(
                                    to_station.clone(),
                                    leg_fields.child("toStation"),
                                )
                            } else {
                                Default::default()
                            },
                            station_group_ids: if leg_fields.has("stationGroupIds") {
                                leg.station_group_ids.clone()
                            } else {
                                vec![]
                            },
                        })
                    })
                    // 駅か種別を引けない区間があれば、その経路は返さない
                    .collect::<Option<Vec<_>>>()?;
                Some(ConnectedRoute {
                    legs,
                    total_seconds: journey.total_seconds,
                })
            })
            .collect();
        Ok(routes)
    }

    /// `from_station_id` から `to_station_id` までの区間の各駅について、始点からの
    /// 推定到着時間(分)を返す。経路候補ごとに両端が含まれる区間だけへ絞り込み、
    /// `direction_id` の有無に関わらず from→to 順になるよう並べ替える。
    async fn estimate_route_arrival_times(
        &self,
        from_station_id: u32,
        to_station_id: u32,
        via_line_ids: &[u32],
        direction_id: Option<u32>,
    ) -> Result<Vec<EstimatedStop>, UseCaseError> {
        let stops = self
            .station_repository
            .get_route_stops_by_station_cd(
                from_station_id,
                to_station_id,
                via_line_ids,
                direction_id,
            )
            .await?;

        let route_row_tree_map = self.build_route_tree_map(&stops);
        let params = arrival_estimation_params();

        let mut result: Vec<EstimatedStop> = Vec::new();
        for group_stops in route_row_tree_map.values() {
            let track = if self.arrival_times_requested() {
                Some(self.track_distances_of(group_stops).await?)
            } else {
                None
            };
            if let Some(segment) = estimate_group_segment(
                group_stops,
                SegmentEndpoints::exact(from_station_id, to_station_id),
                direction_id.is_some(),
                &params,
                track.as_ref(),
            ) {
                result.extend(segment);
            }
        }

        Ok(result)
    }
}

impl<SR, LR, TR, CR> QueryInteractor<SR, LR, TR, CR>
where
    SR: StationRepository,
    LR: LineRepository,
    TR: TrainTypeRepository,
    CR: CompanyRepository,
{
    fn station_requires_group_lookup(&self) -> bool {
        let line = self.station_fields.child("line");
        self.station_fields.has("lines") || line.has("company") || line.has("station")
    }

    fn train_type_fields(&self) -> &Fields {
        if self.fields.has("legs") {
            self.fields.child("legs").child("trainTypes")
        } else if self.fields.has("trainTypes") {
            self.fields.child("trainTypes")
        } else {
            &self.fields
        }
    }

    fn arrival_times_requested(&self) -> bool {
        let stops = self.fields.child("routes").child("stops");
        stops.has("cumulativeMinutes") || stops.has("departureCumulativeMinutes")
    }

    /// 区間 (`legs`) をつないだ経路の到着見込み。`estimateArrivalTimes` と
    /// `trainRoute` の `Estimated` が使い、求め直した較正と線路の長さで推定する。
    /// `connectedRoutes` の所要時間は元の較正で見積もるので、この値とは一致しない。
    async fn estimate_legs(
        &self,
        legs: &[model::RouteLegRequest],
        timing: bool,
    ) -> Result<Vec<EstimatedStop>, UseCaseError> {
        let group_of = self.validate_route_legs(legs).await?;
        let params = arrival_estimation_params();
        let walk_minutes = f64::from(route_search::TRANSFER_WALK_SECONDS) / 60.0;

        let mut result: Vec<EstimatedStop> = Vec::new();
        for (index, leg) in legs.iter().enumerate() {
            // trainRoute と同じく系統の駅列から切り出す。系統に無い乗降駅は駅グループで
            // 引き当てるので、区間の trainTypes のどの種別を lineGroupId にしてもよい
            let stations = self
                .station_repository
                .get_by_line_group_id(leg.line_group_id)
                .await?;
            let group_stops: Vec<&Station> = stations.iter().collect();
            let track = if timing {
                Some(self.track_distances_of(&group_stops).await?)
            } else {
                None
            };
            let (from_group, to_group) =
                (group_of[&leg.from_station_id], group_of[&leg.to_station_id]);
            let segment = estimate_group_segment(
                &group_stops,
                SegmentEndpoints {
                    from_station_cd: leg.from_station_id,
                    to_station_cd: leg.to_station_id,
                    groups: Some((from_group, to_group)),
                },
                false,
                &params,
                track.as_ref(),
            )
            .ok_or_else(|| leg_not_found(leg))?;

            if !timing {
                result.extend(segment);
                continue;
            }

            // 乗換では、乗換駅に歩いて着いた時刻を到着、乗換先の列車を待った後を
            // 出発とする。徒歩と待ち時間の見込みは connectedRoutes と同じ (最初の列車の
            // 待ち時間は含めない)
            let (board_arrival, board_departure) = match result.last() {
                Some(previous) if index > 0 => {
                    let wait_minutes = f64::from(
                        segment
                            .first()
                            .and_then(|e| group_stops.iter().find(|s| s.station_cd == e.station_cd))
                            .map(|s| crate::domain::service_rules::boarding_wait(s))
                            .unwrap_or(0),
                    ) / 60.0;
                    let arrival = previous.cumulative_minutes + walk_minutes;
                    (arrival, arrival + wait_minutes)
                }
                _ => (0.0, 0.0),
            };
            for (position, mut stop) in segment.into_iter().enumerate() {
                if position == 0 {
                    stop.cumulative_minutes = board_arrival;
                    stop.departure_cumulative_minutes = board_departure;
                } else {
                    stop.cumulative_minutes += board_departure;
                    stop.departure_cumulative_minutes += board_departure;
                }
                result.push(stop);
            }
        }
        Ok(result)
    }

    /// 乗換経路の区間の並びが 1 本の経路としてつながっているか確かめる。
    /// 前の区間の降車駅と次の区間の乗車駅は同じ駅グループでなければならない。
    /// 返り値は、区間の乗降駅の `station_cd` -> 駅グループ。
    async fn validate_route_legs(
        &self,
        legs: &[model::RouteLegRequest],
    ) -> Result<HashMap<u32, i32>, UseCaseError> {
        if legs.is_empty() {
            return Err(UseCaseError::InvalidArgument(
                "legs には 1 つ以上の区間を指定してください".to_string(),
            ));
        }
        // connectedRoutes は乗車 MAX_RIDES 本までしか返さない。区間ごとに駅の取得と
        // 推定・付帯情報の付与が走るので、それを超える指定は断る
        if legs.len() > route_search::MAX_RIDES {
            return Err(UseCaseError::InvalidArgument(format!(
                "legs は {} 区間までにしてください",
                route_search::MAX_RIDES
            )));
        }
        let ids: Vec<u32> = legs
            .iter()
            .flat_map(|leg| [leg.from_station_id, leg.to_station_id])
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let group_of: HashMap<u32, i32> = self
            .station_repository
            .get_by_id_vec(&ids)
            .await?
            .into_iter()
            .map(|station| (station.station_cd as u32, station.station_g_cd))
            .collect();
        for id in &ids {
            if !group_of.contains_key(id) {
                return Err(UseCaseError::NotFound {
                    entity_type: "station",
                    entity_id: id.to_string(),
                });
            }
        }
        for pair in legs.windows(2) {
            if group_of[&pair[0].to_station_id] != group_of[&pair[1].from_station_id] {
                return Err(UseCaseError::InvalidArgument(format!(
                    "区間がつながっていません: 降車駅 {} と次の乗車駅 {} は別の駅グループです",
                    pair[0].to_station_id, pair[1].from_station_id
                )));
            }
        }
        Ok(group_of)
    }

    /// 指定された ID の駅に、stations クエリと同じ付帯情報を付けて返す。並びは ID の順。
    /// 線路の長さは付けない (ID の並びが経路の順とは限らない呼び出し元があるため)。
    async fn enriched_stations_by_id_vec(
        &self,
        station_ids: &[u32],
        transport_type: TransportTypeFilter,
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations: Vec<Station> = self
            .station_repository
            .get_by_id_vec(station_ids)
            .await?
            .into_iter()
            .filter(|s| matches_transport_filter(s.transport_type, transport_type))
            .collect();
        self.update_station_vec_with_attributes(stations, None, transport_type, true)
            .await
    }

    /// 系統の駅列で隣り合う駅の組 (環状線の継ぎ目の組を含む) の線路の長さを引いて、
    /// 到着時間推定に渡す表にする。推定が切り出す区間は、系統の駅列の連続した区間か
    /// 継ぎ目を跨ぐ弧なので、この組だけで足りる。
    async fn track_distances_of(&self, group: &[&Station]) -> Result<TrackDistances, UseCaseError> {
        let mut pairs: Vec<(u32, u32)> = group
            .windows(2)
            .map(|w| (w[0].station_cd as u32, w[1].station_cd as u32))
            .collect();
        if let (Some(first), Some(last)) = (group.first(), group.last()) {
            if group.len() > 2 {
                pairs.push((last.station_cd as u32, first.station_cd as u32));
            }
        }
        let distances = self.station_repository.get_track_distances(&pairs).await?;
        Ok(pairs
            .into_iter()
            .zip(distances)
            .filter_map(|((a, b), d)| d.map(|d| (track_distance_key(a as i32, b as i32), d)))
            .collect())
    }

    /// 返す駅の並びで隣り合う 2 駅のあいだの線路の長さを、後ろの駅の
    /// `track_distance_from_previous` に入れる。先頭の駅は `None` のまま。
    ///
    /// 並びが確定してから呼ぶこと (長さは並びの隣どうしで決まる)。
    async fn attach_track_distances(&self, stations: &mut [Station]) -> Result<(), UseCaseError> {
        if !self.station_fields.has("trackDistanceFromPrevious") || stations.len() < 2 {
            return Ok(());
        }
        let pairs: Vec<(u32, u32)> = stations
            .windows(2)
            .map(|w| (w[0].station_cd as u32, w[1].station_cd as u32))
            .collect();
        let distances = self.station_repository.get_track_distances(&pairs).await?;
        for (station, distance) in stations[1..].iter_mut().zip(distances) {
            station.track_distance_from_previous = distance;
        }
        Ok(())
    }

    /// 切り出した系統の駅列に付帯情報を付け、走行区間にする。
    async fn train_route_segments(
        &self,
        sliced: Vec<Station>,
        line_group_id: u32,
    ) -> Result<Vec<model::TrainRouteSegment>, UseCaseError> {
        let mut sliced = self
            .update_station_vec_with_attributes(
                sliced,
                Some(line_group_id),
                TransportTypeFilter::RailAndBus,
                false,
            )
            .await?;
        self.attach_track_distances(&mut sliced).await?;

        let mut segments: Vec<model::TrainRouteSegment> = Vec::with_capacity(sliced.len());
        // 経路スライス内で路線ごとに通過駅があるか。通過駅が無い路線では優等種別でも
        // 実質各駅停車として走る(東急田園都市線の急行が半蔵門線内で各駅停車になる
        // 直通など)ため、種別の速度を適用せず各停(Default)として扱う。
        // arrival_estimation と同様に端点は常に停車扱いとし、中間の通過駅だけを
        // 優等扱いの根拠にする。
        let sliced_len = sliced.len();
        let mut line_has_pass: std::collections::HashMap<i32, bool> =
            std::collections::HashMap::new();
        for (i, station) in sliced.iter().enumerate() {
            let is_endpoint = i == 0 || i + 1 == sliced_len;
            let passed = !is_endpoint
                && (station.stop_condition == model::StopCondition::Not || station.pass == Some(1));
            let entry = line_has_pass.entry(station.line_cd).or_insert(false);
            *entry = *entry || passed;
        }
        let mut prev_stop: Option<(f64, f64, i32)> = None;
        for station in sliced {
            let stops = station.stop_condition != model::StopCondition::Not;

            let distance_from_previous = match prev_stop {
                Some((plat, plon, _)) => haversine_distance(plat, plon, station.lat, station.lon),
                None => 0.0,
            };

            let is_bus = station.transport_type == TransportType::Bus;
            let kind = station.train_type.as_ref().and_then(|tt| tt.kind);
            let effective_kind = if line_has_pass
                .get(&station.line_cd)
                .copied()
                .unwrap_or(false)
            {
                kind
            } else {
                None
            };
            let mut profile =
                resolve_speed_profile(station.line_cd, station.line_type, is_bus, effective_kind);
            // 隣接駅ペア単位の較正(GTFS 実ダイヤ由来)があれば、このセグメントの
            // 最高速度を路線単位のプロファイルより優先して上書きする(各停系のみ)。
            // Legacy はオートモードの走り方を変えないよう、凍結した表を引く。
            if !is_bus {
                if let Some((_, _, prev_cd)) = prev_stop {
                    if let Some(v_kmh) = legacy_segment_speed_override_kmh(
                        station.line_cd,
                        prev_cd,
                        station.station_cd,
                        effective_kind,
                    ) {
                        profile.max_speed = v_kmh / 3.6;
                    }
                }
            }
            prev_stop = Some((station.lat, station.lon, station.station_cd));

            let model_station =
                model::Station::project(station, self.fields.child("segments").child("station"));
            segments.push(model::TrainRouteSegment {
                station: Some(model_station),
                stops,
                distance_from_previous,
                max_speed: profile.max_speed,
                max_acceleration: profile.max_acceleration,
                max_deceleration: profile.max_deceleration,
                arrival_cumulative_minutes: None,
                departure_cumulative_minutes: None,
            });
        }

        Ok(segments)
    }

    async fn get_stations_by_group_id_vec_no_types(
        &self,
        station_group_id_vec: &[u32],
    ) -> Result<Vec<Station>, UseCaseError> {
        let stations = self
            .station_repository
            .get_by_station_group_id_vec_no_types(station_group_id_vec)
            .await?;

        Ok(stations)
    }

    async fn get_lines_by_station_group_id_vec_no_types(
        &self,
        station_group_id_vec: &[u32],
    ) -> Result<Vec<Line>, UseCaseError> {
        let lines = self
            .line_repository
            .get_by_station_group_id_vec_no_types(station_group_id_vec)
            .await?;

        Ok(lines)
    }

    async fn get_bus_stops_near_stations(
        &self,
        coords: &[(u32, f64, f64)],
        limit_per_station: u32,
        radius_meters: f64,
    ) -> Result<Vec<(u32, Station)>, UseCaseError> {
        let result = self
            .station_repository
            .get_bus_stops_near_stations(coords, limit_per_station, radius_meters)
            .await?;

        Ok(result)
    }

    /// 走行画面に渡すバス停へ、のりばごとの座標から鉄道の乗換候補を付ける。
    async fn add_nearby_rail_transfers(
        &self,
        stations: &mut [Station],
        transport_type: TransportTypeFilter,
    ) -> Result<(), UseCaseError> {
        if !self.station_fields.has("lines") || transport_type != TransportTypeFilter::RailAndBus {
            return Ok(());
        }

        let mut seen_stops = HashSet::new();
        let coords: Vec<_> = stations
            .iter()
            .filter(|stop| {
                stop.transport_type == TransportType::Bus && seen_stops.insert(stop.station_cd)
            })
            .map(|stop| (stop.station_cd, stop.lat, stop.lon))
            .collect();
        if coords.is_empty() {
            return Ok(());
        }

        let candidates = self
            .station_repository
            .get_rail_stations_near_bus_stops(&coords, NEARBY_RAIL_STATION_RADIUS_METERS)
            .await?;
        if candidates.is_empty() {
            return Ok(());
        }
        let mut company_ids: Vec<u32> = candidates
            .values()
            .flatten()
            .filter_map(|station| station.company_cd.map(|id| id as u32))
            .collect();
        company_ids.sort_unstable();
        company_ids.dedup();
        let companies: HashMap<_, _> = self
            .find_company_by_id_vec(&company_ids)
            .await?
            .into_iter()
            .map(|company| (company.company_cd, company))
            .collect();

        let include_station = self.station_fields.child("lines").has("station");
        for stop in stations {
            let Some(nearby_stations) = candidates.get(&stop.station_cd) else {
                continue;
            };
            let mut seen_lines: HashSet<_> = stop.lines.iter().map(|line| line.line_cd).collect();
            for station in nearby_stations {
                if seen_lines.insert(station.line_cd) {
                    let mut line = self.extract_line_from_station(station);
                    line.line_symbols = self.get_line_symbols(&line);
                    line.company = companies.get(&line.company_cd).cloned().map(Box::new);
                    if include_station {
                        let mut station = station.clone();
                        station.station_numbers = self.get_station_numbers(&station);
                        line.station = Some(Box::new(station));
                    }
                    stop.lines.push(line);
                }
            }
        }
        Ok(())
    }

    /// 駅と接続路線に表示用の属性を補い、自路線では元の停車位置を保持する。
    async fn update_station_vec_with_attributes(
        &self,
        stations: Vec<Station>,
        line_group_id: Option<u32>,
        transport_type: TransportTypeFilter,
        skip_types_join: bool,
    ) -> Result<Vec<Station>, UseCaseError> {
        self.update_station_vec_with_attributes_inner(
            stations,
            line_group_id,
            transport_type,
            skip_types_join,
            None,
        )
        .await
    }

    async fn update_station_vec_with_attributes_inner(
        &self,
        mut stations: Vec<Station>,
        line_group_id: Option<u32>,
        transport_type: TransportTypeFilter,
        skip_types_join: bool,
        prefetched_group_stations: Option<Vec<Station>>,
    ) -> Result<Vec<Station>, UseCaseError> {
        let fields = &self.station_fields;
        let line = fields.child("line");
        if !self.station_requires_group_lookup() {
            let types = if fields.has("trainType") && line_group_id.is_some() {
                let ids = stations
                    .iter()
                    .map(|station| station.station_cd as u32)
                    .collect::<Vec<_>>();
                self.get_train_types_by_station_id_vec(&ids, line_group_id)
                    .await?
            } else {
                vec![]
            };
            let types = StationTrainTypes::new(&types);
            for station in &mut stations {
                if let Some(tt) = types.get(station) {
                    station.train_type = Some(Box::new(tt.clone()));
                }
                if fields.has("stationNumbers") {
                    station.station_numbers = self.get_station_numbers(station);
                }
                if fields.has("line") {
                    let mut own_line = self.extract_line_from_station(station);
                    if line.has("lineSymbols") {
                        own_line.line_symbols = self.get_line_symbols(&own_line);
                    }
                    station.line = Some(Box::new(own_line));
                }
            }
            return Ok(stations);
        }
        let mut station_group_ids: Vec<u32> = stations
            .iter()
            .map(|station| station.station_g_cd as u32)
            .collect();
        station_group_ids.sort_unstable();
        station_group_ids.dedup();

        // Determine if bus enrichment is needed
        let should_include_bus_routes =
            fields.has("lines") && transport_type == TransportTypeFilter::RailAndBus;

        // Collect unique coordinates for batch bus stop lookup
        let unique_bus_coords: Vec<(u32, f64, f64)> = if should_include_bus_routes {
            let mut seen = std::collections::HashSet::new();
            stations
                .iter()
                .filter(|s| s.transport_type == TransportType::Rail && seen.insert(s.station_g_cd))
                .map(|s| (s.station_g_cd as u32, s.lat, s.lon))
                .collect()
        } else {
            vec![]
        };

        // 候補は駅グループごとに 1 つの代表座標で引くが、採否は駅ごとの座標で
        // 決まる。代表座標と各駅の座標の隔たりぶんを半径に足しておかないと、
        // 代表からは半径の外だが同じグループの別の駅からは内側、というバス停を
        // 取りこぼす。
        let bus_search_radius_meters = if should_include_bus_routes {
            let anchors: HashMap<i32, (f64, f64)> = unique_bus_coords
                .iter()
                .map(|&(group_id, lat, lon)| (group_id as i32, (lat, lon)))
                .collect();
            let max_offset = stations
                .iter()
                .filter(|s| s.transport_type == TransportType::Rail)
                .filter_map(|s| {
                    anchors
                        .get(&s.station_g_cd)
                        .map(|&(lat, lon)| haversine_distance(lat, lon, s.lat, s.lon))
                })
                .fold(0.0_f64, f64::max);
            NEARBY_BUS_STOP_RADIUS_METERS + max_offset
        } else {
            0.0
        };

        // Phase 1: independent lookups in parallel.
        // When skip_types_join is true, skip the expensive train-type lookups
        // (used by the lineListStations query).
        // Also batch-fetch bus stop candidates in parallel.
        // 半径内の候補をすべて取得する。停留所は路線ごとの行なので、固定件数で
        // 打ち切ると同じバス停グループの一部路線だけ station が欠落する。
        let (stations_by_group_ids, lines, bus_candidates_flat) = if skip_types_join {
            if let Some(prefetched) = prefetched_group_stations {
                // Group stations already fetched by expanded primary query
                let (lines, bus) = tokio::try_join!(
                    self.get_lines_by_station_group_id_vec_no_types(&station_group_ids),
                    self.get_bus_stops_near_stations(
                        &unique_bus_coords,
                        u32::MAX,
                        bus_search_radius_meters
                    ),
                )?;
                (prefetched, lines, bus)
            } else {
                tokio::try_join!(
                    self.get_stations_by_group_id_vec_no_types(&station_group_ids),
                    self.get_lines_by_station_group_id_vec_no_types(&station_group_ids),
                    self.get_bus_stops_near_stations(
                        &unique_bus_coords,
                        u32::MAX,
                        bus_search_radius_meters
                    ),
                )?
            }
        } else {
            let (s, l) = tokio::try_join!(
                self.get_stations_by_group_id_vec(&station_group_ids),
                self.get_lines_by_station_group_id_vec(&station_group_ids),
            )?;
            let bus = self
                .get_bus_stops_near_stations(&unique_bus_coords, u32::MAX, bus_search_radius_meters)
                .await?;
            (s, l, bus)
        };

        // Build bus candidate cache from batch results
        let mut bus_candidate_cache: std::collections::HashMap<i32, Vec<Station>> =
            std::collections::HashMap::new();
        for (source_g_cd, station) in bus_candidates_flat {
            bus_candidate_cache
                .entry(source_g_cd as i32)
                .or_default()
                .push(station);
        }

        // Collect all bus station group IDs for batch bus lines fetch.
        // 候補は駅グループの代表座標の検索半径内にある全件で、実際に採用される
        // のは各駅の座標から NEARBY_BUS_STOP_RADIUS_METERS 以内のものだけ。
        // ここで先に絞らないと、採用されないバス停の駅グループぶんまで路線を
        // 引くことになり、経路が長いほど無駄が増える。
        // 採否の判定は下の駅ごとのループと同じ式を使う。
        let mut all_bus_station_group_ids: Vec<u32> = stations
            .iter()
            .filter(|s| s.transport_type == TransportType::Rail)
            .filter_map(|s| bus_candidate_cache.get(&s.station_g_cd).map(|c| (s, c)))
            .flat_map(|(station, candidates)| {
                candidates
                    .iter()
                    .filter(move |bus_stop| {
                        haversine_distance(station.lat, station.lon, bus_stop.lat, bus_stop.lon)
                            <= NEARBY_BUS_STOP_RADIUS_METERS
                    })
                    .map(|bus_stop| bus_stop.station_g_cd as u32)
            })
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        all_bus_station_group_ids.sort_unstable();

        let station_ids = stations_by_group_ids
            .iter()
            .map(|station| station.station_cd as u32)
            .collect::<Vec<u32>>();

        // Collect company IDs from rail lines
        // 路線ごとに重複した会社IDをそのままIN句に並べないよう先に一意化する
        let transfer = fields.child("lines");
        let need_companies = line.has("company") || transfer.has("company");
        let mut company_ids: Vec<u32> = if need_companies {
            lines.iter().map(|l| l.company_cd as u32).collect()
        } else {
            vec![]
        };
        company_ids.sort_unstable();
        company_ids.dedup();

        // Phase 2: dependent queries in parallel
        // Fetch companies, train types, and all bus lines in one batch
        let (companies, train_types, all_bus_lines) = tokio::try_join!(
            self.find_company_by_id_vec(&company_ids),
            self.get_train_types_by_station_id_vec(&station_ids, line_group_id),
            self.get_lines_by_station_group_id_vec(&all_bus_station_group_ids),
        )?;

        // Collect bus company IDs and fetch any missing companies
        let bus_company_ids: Vec<u32> = all_bus_lines.iter().map(|l| l.company_cd as u32).collect();
        if need_companies {
            company_ids.extend(bus_company_ids);
        }
        company_ids.sort_unstable();
        company_ids.dedup();

        // Build HashMap for O(1) company lookup
        let mut company_map: std::collections::HashMap<i32, Company> =
            companies.into_iter().map(|c| (c.company_cd, c)).collect();

        // Fetch any bus companies not already in the map
        let missing_company_ids: Vec<u32> = company_ids
            .iter()
            .filter(|id| !company_map.contains_key(&(**id as i32)))
            .copied()
            .collect();
        if !missing_company_ids.is_empty() {
            let extra_companies = self.find_company_by_id_vec(&missing_company_ids).await?;
            for c in extra_companies {
                company_map.insert(c.company_cd, c);
            }
        }

        // Pre-index bus lines by station_g_cd for O(1) lookup
        let mut bus_lines_by_g_cd: std::collections::HashMap<i32, Vec<&Line>> =
            std::collections::HashMap::new();
        for bus_line in &all_bus_lines {
            if let Some(g_cd) = bus_line.station_g_cd {
                bus_lines_by_g_cd.entry(g_cd).or_default().push(bus_line);
            }
        }

        // SST 行を優先して O(1) で種別を取得する。
        let train_type_map = StationTrainTypes::new(&train_types);

        // 同一系統・グループに複数のポールがあっても、自路線は駅IDで特定する。
        let station_lookup_by_id: std::collections::HashMap<i32, &Station> = stations_by_group_ids
            .iter()
            .map(|s| (s.station_cd, s))
            .collect();

        // Build lookup map for stations_by_group_ids: (line_cd, station_g_cd) -> Station
        let station_lookup: std::collections::HashMap<(i32, i32), &Station> = stations_by_group_ids
            .iter()
            .map(|s| ((s.line_cd, s.station_g_cd), s))
            .collect();

        // Pre-index lines by station_g_cd for O(1) lookup instead of O(n*m) linear scan
        let mut lines_by_g_cd: std::collections::HashMap<i32, Vec<usize>> =
            std::collections::HashMap::new();
        for (idx, line) in lines.iter().enumerate() {
            if let Some(g_cd) = line.station_g_cd {
                lines_by_g_cd.entry(g_cd).or_default().push(idx);
            }
        }

        for station in stations.iter_mut() {
            let mut own_line = self.extract_line_from_station(station);
            if line.has("lineSymbols") {
                own_line.line_symbols = self.get_line_symbols(&own_line);
            }
            own_line.company = company_map.get(&own_line.company_cd).cloned().map(Box::new);

            if fields.has("stationNumbers")
                || line.child("station").has("stationNumbers")
                || transfer.child("station").has("stationNumbers")
            {
                station.station_numbers = self.get_station_numbers(station);
            }
            if let Some(tt) = train_type_map.get(station).cloned().map(Box::new) {
                station.train_type = Some(tt);
            }

            if line.has("station") || (transfer.has("station") && station.sst_id.is_some()) {
                own_line.station = Some(Box::new(station.clone()));
            }
            station.line = Some(Box::new(own_line));
            if !fields.has("lines") {
                continue;
            }

            let mut seen_line_cds = std::collections::HashSet::new();
            let mut station_lines: Vec<Line> = lines_by_g_cd
                .get(&station.station_g_cd)
                .map(|indices| {
                    indices
                        .iter()
                        .filter_map(|&idx| {
                            let l = &lines[idx];
                            if seen_line_cds.insert(l.line_cd)
                                && matches_transport_filter(l.transport_type, transport_type)
                            {
                                Some(l.clone())
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            // For rail stations, add nearby bus routes from pre-fetched data
            if station.transport_type == TransportType::Rail && should_include_bus_routes {
                if let Some(candidates) = bus_candidate_cache.get(&station.station_g_cd) {
                    // Apply 300m filter from this station's exact coordinates
                    let nearby_bus_stops: Vec<&Station> = candidates
                        .iter()
                        .filter(|bus_stop| {
                            haversine_distance(station.lat, station.lon, bus_stop.lat, bus_stop.lon)
                                <= NEARBY_BUS_STOP_RADIUS_METERS
                        })
                        .collect();

                    if !nearby_bus_stops.is_empty() {
                        // Collect bus lines from pre-fetched data, iterating
                        // nearby_bus_stops in order (distance-sorted) to preserve
                        // deterministic ordering.
                        let mut seen_bus_g_cds = std::collections::HashSet::new();
                        let mut seen_bus_line_cds = std::collections::HashSet::new();
                        let mut bus_lines: Vec<Line> = Vec::new();
                        for bus_stop in &nearby_bus_stops {
                            if seen_bus_g_cds.insert(bus_stop.station_g_cd) {
                                if let Some(lines_for_g_cd) =
                                    bus_lines_by_g_cd.get(&bus_stop.station_g_cd)
                                {
                                    for &bus_line in lines_for_g_cd {
                                        if bus_line.transport_type == TransportType::Bus
                                            && seen_bus_line_cds.insert(bus_line.line_cd)
                                        {
                                            bus_lines.push(bus_line.clone());
                                        }
                                    }
                                }
                            }
                        }

                        // Build stop-per-line map; first (closest) stop wins
                        let mut bus_stop_by_line_cd: std::collections::HashMap<i32, &Station> =
                            std::collections::HashMap::new();
                        for bus_stop in &nearby_bus_stops {
                            if seen_bus_line_cds.contains(&bus_stop.line_cd) {
                                bus_stop_by_line_cd
                                    .entry(bus_stop.line_cd)
                                    .or_insert(bus_stop);
                            }
                        }

                        for bus_line in bus_lines.iter_mut() {
                            if transfer.has("lineSymbols") {
                                bus_line.line_symbols = self.get_line_symbols(bus_line);
                            }
                            if !transfer.has("station") {
                                continue;
                            }
                            if let Some(&bus_stop) = bus_stop_by_line_cd.get(&bus_line.line_cd) {
                                let mut station_copy = bus_stop.clone();
                                station_copy.station_numbers =
                                    self.get_station_numbers(&station_copy);
                                bus_line.station = Some(Box::new(station_copy));
                            }
                        }

                        for bus_line in bus_lines {
                            if seen_line_cds.insert(bus_line.line_cd) {
                                station_lines.push(bus_line);
                            }
                        }
                    }
                }
            }

            for line in station_lines.iter_mut() {
                line.company = company_map.get(&line.company_cd).cloned().map(Box::new);
                if transfer.has("lineSymbols") {
                    line.line_symbols = self.get_line_symbols(line);
                }
                if !transfer.has("station") {
                    continue;
                }
                // SST 行のある自路線は停車順上の出現を保持し、なければ駅IDで引く。
                let same_line_station = if line.line_cd != station.line_cd {
                    None
                } else if station.sst_id.is_some() {
                    station
                        .line
                        .as_ref()
                        .and_then(|line| line.station.as_deref())
                } else {
                    station_lookup_by_id.get(&station.station_cd).copied()
                };
                let station_ref = same_line_station.or_else(|| {
                    station_lookup
                        .get(&(line.line_cd, station.station_g_cd))
                        .copied()
                });
                if let Some(station_ref) = station_ref {
                    let mut station_copy = station_ref.clone();
                    let station_numbers: Vec<StationNumber> =
                        self.get_station_numbers(&station_copy);
                    station_copy.station_numbers = station_numbers;
                    if station_copy.station_cd == station.station_cd {
                        station_copy.train_type = station.train_type.clone();
                    } else if let Some(tt) =
                        train_type_map.get(&station_copy).cloned().map(Box::new)
                    {
                        station_copy.train_type = Some(tt);
                    }
                    line.station = Some(Box::new(station_copy));
                }
            }
            station.lines = station_lines;
        }

        Ok(stations)
    }

    /// 停車駅を系統ごとにまとめる。
    ///
    /// 経路の取得は系統に属さない駅も返す。それらは経路候補を構成しないので
    /// ここで落とす。以前は `expect` していたため、そうした駅が 1 件でもあると
    /// 応答を返せずに落ちていた。
    fn build_route_tree_map<'a>(&self, stops: &'a [Station]) -> BTreeMap<i32, Vec<&'a Station>> {
        stops
            .iter()
            .filter_map(|stop| stop.line_group_cd.map(|group| (group, stop)))
            .fold(
                BTreeMap::new(),
                |mut acc: BTreeMap<i32, Vec<&'a Station>>, (line_group_cd, stop)| {
                    acc.entry(line_group_cd).or_default().push(stop);
                    acc
                },
            )
    }

    /// `routeTypes` と同じ形に、系統が走る路線 (`lines`) と先頭の路線 (`line`) を
    /// 列車種別へ付ける。`tt_lines` は `get_by_line_group_id_vec` で取った路線に
    /// 路線記号を付けたもの。
    fn attach_train_type_lines(
        &self,
        train_type: &mut TrainType,
        tt_lines: &[Line],
        train_type_by_type_cd: &HashMap<i32, TrainType>,
    ) {
        let mut seen_line_cds = HashSet::new();
        train_type.lines = tt_lines
            .iter()
            .filter(|line| {
                line.line_group_cd == train_type.line_group_cd && seen_line_cds.insert(line.line_cd)
            })
            .map(|line| Line {
                line_cd: line.line_cd,
                company_cd: line.company_cd,
                company: None,
                line_name: line.line_name.clone(),
                line_name_k: line.line_name_k.clone(),
                line_name_h: line.line_name_h.clone(),
                line_name_r: line.line_name_r.clone(),
                line_name_zh: line.line_name_zh.clone(),
                line_name_ko: line.line_name_ko.clone(),
                line_color_c: line.line_color_c.clone(),
                line_type: line.line_type,
                line_symbols: line.line_symbols.clone(),
                line_symbol1: line.line_symbol1.clone(),
                line_symbol2: line.line_symbol2.clone(),
                line_symbol3: line.line_symbol3.clone(),
                line_symbol4: line.line_symbol4.clone(),
                line_symbol1_color: line.line_symbol1_color.clone(),
                line_symbol2_color: line.line_symbol2_color.clone(),
                line_symbol3_color: line.line_symbol3_color.clone(),
                line_symbol4_color: line.line_symbol4_color.clone(),
                line_symbol1_shape: line.line_symbol1_shape.clone(),
                line_symbol2_shape: line.line_symbol2_shape.clone(),
                line_symbol3_shape: line.line_symbol3_shape.clone(),
                line_symbol4_shape: line.line_symbol4_shape.clone(),
                e_status: line.e_status,
                e_sort: line.e_sort,
                average_distance: line.average_distance,
                station: None,
                train_type: line
                    .type_cd
                    .and_then(|cd| train_type_by_type_cd.get(&cd).cloned())
                    .map(Box::new),
                line_group_cd: line.line_group_cd,
                station_cd: line.station_cd,
                station_g_cd: line.station_g_cd,
                type_cd: line.type_cd,
                transport_type: line.transport_type,
            })
            .collect::<Vec<Line>>();

        // Set the line field to the first line in the lines vector
        train_type.line = train_type.lines.first().cloned().map(Box::new);
    }

    fn build_station_from_row(
        &self,
        row: &Station,
        extracted_line: &Line,
        train_type: Option<Box<TrainType>>,
    ) -> Station {
        Station {
            station_cd: row.station_cd,
            station_g_cd: row.station_g_cd,
            station_name: row.station_name.clone(),
            station_name_k: row.station_name_k.clone(),
            station_name_r: row.station_name_r.clone(),
            station_name_zh: row.station_name_zh.clone(),
            station_name_ko: row.station_name_ko.clone(),
            station_numbers: self.get_station_numbers(row),
            station_number1: row.station_number1.clone(),
            station_number2: row.station_number2.clone(),
            station_number3: row.station_number3.clone(),
            station_number4: row.station_number4.clone(),
            three_letter_code: row.three_letter_code.clone(),
            platform_code: row.platform_code.clone(),
            line_cd: row.line_cd,
            line: Some(Box::new(extracted_line.clone())),
            lines: vec![],
            pref_cd: row.pref_cd,
            post: row.post.clone(),
            address: row.address.clone(),
            lon: row.lon,
            lat: row.lat,
            open_ymd: row.open_ymd.clone(),
            close_ymd: row.close_ymd.clone(),
            e_status: row.e_status,
            e_sort: row.e_sort,
            stop_condition: row.stop_condition,
            distance: row.distance,
            track_distance_from_previous: row.track_distance_from_previous,
            train_type,
            has_train_types: row.has_train_types,
            company_cd: row.company_cd,
            line_name: row.line_name.clone(),
            line_name_k: row.line_name_k.clone(),
            line_name_h: row.line_name_h.clone(),
            line_name_r: row.line_name_r.clone(),
            line_name_zh: row.line_name_zh.clone(),
            line_name_ko: row.line_name_ko.clone(),
            line_color_c: row.line_color_c.clone(),
            line_type: row.line_type,
            line_symbol1: row.line_symbol1.clone(),
            line_symbol2: row.line_symbol2.clone(),
            line_symbol3: row.line_symbol3.clone(),
            line_symbol4: row.line_symbol4.clone(),
            line_symbol1_color: row.line_symbol1_color.clone(),
            line_symbol2_color: row.line_symbol2_color.clone(),
            line_symbol3_color: row.line_symbol3_color.clone(),
            line_symbol4_color: row.line_symbol4_color.clone(),
            line_symbol1_shape: row.line_symbol1_shape.clone(),
            line_symbol2_shape: row.line_symbol2_shape.clone(),
            line_symbol3_shape: row.line_symbol3_shape.clone(),
            line_symbol4_shape: row.line_symbol4_shape.clone(),
            average_distance: row.average_distance,
            type_id: row.type_id,
            sst_id: row.sst_id,
            type_cd: row.type_cd,
            line_group_cd: row.line_group_cd,
            pass: row.pass,
            type_name: row.type_name.clone(),
            type_name_k: row.type_name_k.clone(),
            type_name_r: row.type_name_r.clone(),
            type_name_zh: row.type_name_zh.clone(),
            type_name_ko: row.type_name_ko.clone(),
            color: row.color.clone(),
            direction: row.direction,
            kind: row.kind,
            transport_type: row.transport_type,
        }
    }
}

/// 系統の駅列から切り出す区間の両端。
#[derive(Clone, Copy)]
struct SegmentEndpoints {
    from_station_cd: u32,
    to_station_cd: u32,
    /// 指定すると、`station_cd` が系統に無い端を同じ駅グループ (from, to) の駅で
    /// 引き当てる。乗換経路の区間で、選んだ種別が区間の乗降駅とは別の路線の駅に
    /// 止まる場合 (中央線快速の三鷹と中央・総武線の三鷹など) に使う。
    groups: Option<(i32, i32)>,
}

impl SegmentEndpoints {
    fn exact(from_station_cd: u32, to_station_cd: u32) -> Self {
        Self {
            from_station_cd,
            to_station_cd,
            groups: None,
        }
    }

    /// 駅列の中の両端の位置。`station_cd` が一致する駅を優先し、無い端だけ駅
    /// グループで探す。直通系統は接続駅で同じ駅グループの駅を 2 行持つ (宇都宮線の
    /// 上野と上野東京ラインの上野など) ので、候補が複数あれば区間が最も短くなる
    /// 組を選ぶ (同じ長さなら先の行)。両端が同じ位置なら `None`。
    fn positions(&self, stations: &[&Station]) -> Option<(usize, usize)> {
        let candidates = |station_cd: u32, group: Option<i32>| -> Vec<usize> {
            let exact: Vec<usize> = stations
                .iter()
                .position(|s| s.station_cd as u32 == station_cd)
                .into_iter()
                .collect();
            if !exact.is_empty() {
                return exact;
            }
            let Some(group) = group else {
                return exact;
            };
            stations
                .iter()
                .enumerate()
                .filter(|(_, s)| s.station_g_cd == group)
                .map(|(index, _)| index)
                .collect()
        };
        let froms = candidates(self.from_station_cd, self.groups.map(|(from, _)| from));
        let tos = candidates(self.to_station_cd, self.groups.map(|(_, to)| to));
        froms
            .iter()
            .flat_map(|&from| tos.iter().map(move |&to| (from, to)))
            .filter(|(from, to)| from != to)
            .min_by_key(|(from, to)| from.abs_diff(*to))
    }
}

/// 1 系統の駅列 (sst.id 順) から `endpoints` の区間を切り出し、始点からの推定到着
/// 時間を返す。両駅が含まれない、または同じ駅なら `None`。
///
/// 先頭駅が末尾にも重複格納された「閉じた」環状データ (ポートライナー等) は重複
/// 終端を除いてから扱う。環状経路 (山手線・大阪環状線など) は、線形スライスだと
/// 格納順の継ぎ目 (例: 品川⇔大崎) を跨ぐ乗車で逆側の弧を返してしまうため、
/// シームをラップする弧を選ぶ (`directed` なら格納順、そうでなければ短い方)。
/// 迂回係数の較正母数には切り出し前の系統全体を渡す (切り出した区間の駅間隔が
/// 路線平均と異なると較正が破綻するため)。
fn estimate_group_segment(
    group_stops: &[&Station],
    endpoints: SegmentEndpoints,
    directed: bool,
    params: &EstimationParams,
    track: Option<&TrackDistances>,
) -> Option<Vec<EstimatedStop>> {
    let mut route_stops: &[&Station] = group_stops;
    if route_stops.len() > 1
        && route_stops[0].station_cd == route_stops[route_stops.len() - 1].station_cd
    {
        route_stops = &route_stops[..route_stops.len() - 1];
    }
    let (from, to) = endpoints.positions(route_stops)?;
    let owned;
    let segment = if is_circular_route(route_stops) {
        owned = select_circular_arc(route_stops, from, to, directed);
        owned.as_slice()
    } else if from < to {
        &route_stops[from..=to]
    } else {
        owned = route_stops[to..=from]
            .iter()
            .rev()
            .copied()
            .collect::<Vec<_>>();
        owned.as_slice()
    };
    Some(match track {
        Some(track) => {
            estimate_arrival_minutes_with_track(segment, route_stops, params, Some(track))
        }
        None => segment
            .iter()
            .enumerate()
            .map(|(i, station)| EstimatedStop {
                station_cd: station.station_cd,
                station_g_cd: station.station_g_cd,
                line_group_cd: station.line_group_cd.or(Some(station.line_cd)),
                stops_here: is_stop(station, i == 0 || i + 1 == segment.len()),
                cumulative_minutes: 0.0,
                departure_cumulative_minutes: 0.0,
                max_speed_kmh: 0.0,
            })
            .collect(),
    })
}

/// 1 系統の駅列 (sst.id 順) から `endpoints` の区間を進行順に切り出す。環状経路は [`estimate_group_segment`] と同じく短い方の弧を取るので、
/// 乗換経路の区間の走行区間と推定到着時間が同じ駅列になる。両駅が含まれない、
/// または同じ駅なら `None`。
fn slice_group_stations(
    mut stations: Vec<Station>,
    endpoints: SegmentEndpoints,
) -> Option<Vec<Station>> {
    if stations.len() > 1 && stations[0].station_cd == stations[stations.len() - 1].station_cd {
        stations.pop();
    }
    let refs: Vec<&Station> = stations.iter().collect();
    let (from, to) = endpoints.positions(&refs)?;
    Some(if is_circular_route(&refs) {
        select_circular_arc(&refs, from, to, false)
            .into_iter()
            .cloned()
            .collect()
    } else if from < to {
        stations[from..=to].to_vec()
    } else {
        let mut segment = stations[to..=from].to_vec();
        segment.reverse();
        segment
    })
}

fn is_bus_station(station: &Station) -> bool {
    station.transport_type == TransportType::Bus
}

/// `trainRoute` (lineGroupId 指定) が返す駅列 `sliced` の到着見込み。
///
/// 迂回係数の較正母数には、切り出す前の系統全体 `group` を渡す
/// (`estimate_group_segment` と同じく、閉じた環状データの重複終端は除く)。
/// バスの駅を含むときは推定のモデルの対象外として `None` を返す。
fn estimate_train_route_slice(
    sliced: &[Station],
    group: &[Station],
    track: &TrackDistances,
) -> Option<Vec<EstimatedStop>> {
    if sliced.iter().any(is_bus_station) {
        return None;
    }
    let stops: Vec<&Station> = sliced.iter().collect();
    let mut route: Vec<&Station> = group.iter().collect();
    if route.len() > 1 && route[0].station_cd == route[route.len() - 1].station_cd {
        route.pop();
    }
    Some(estimate_arrival_minutes_with_track(
        &stops,
        &route,
        &arrival_estimation_params(),
        Some(track),
    ))
}

/// 到着見込み (`estimateArrivalTimes` と `trainRoute` の `Estimated`) の推定の
/// パラメータ。駅間の距離に線路の長さを使う前提で求め直した較正を使う。
/// `connectedRoutes` も同じパラメータを使う。
fn arrival_estimation_params() -> EstimationParams {
    crate::domain::arrival_estimation::routing_estimation_params()
}

/// `trainRoute` の区間の値を、到着見込み `estimated` のモデルの値に置き換える
/// (`TrainRouteModel::Estimated`)。
///
/// 停車・通過、最高速度、加減速、到着・出発の見込みを、すべて推定が使った値に
/// そろえる。停車の判定もそろえるのは、クライアントが停車駅で区切った区間と、
/// 見込みの付いた停車駅がずれないようにするため。`estimated` は `segments` と
/// 同じ駅列に対するもので、並びがずれていれば別の駅の値を返すことになるので
/// エラーにする。
fn apply_estimated_model(
    segments: &mut [model::TrainRouteSegment],
    estimated: &[EstimatedStop],
) -> Result<(), UseCaseError> {
    let aligned = segments.len() == estimated.len()
        && segments.iter().zip(estimated).all(|(segment, stop)| {
            segment
                .station
                .as_ref()
                .map(|station| i64::from(station.id))
                == Some(i64::from(stop.station_cd))
        });
    if !aligned {
        return Err(UseCaseError::Unexpected(
            "trainRoute の駅列と到着見込みの駅列が一致しません".to_string(),
        ));
    }
    let params = EstimationParams::default();
    for (segment, stop) in segments.iter_mut().zip(estimated) {
        segment.stops = stop.stops_here;
        segment.max_speed = stop.max_speed_kmh / 3.6;
        segment.max_acceleration = params.accel;
        segment.max_deceleration = params.decel;
        segment.arrival_cumulative_minutes = Some(stop.cumulative_minutes);
        segment.departure_cumulative_minutes = Some(stop.departure_cumulative_minutes);
    }
    Ok(())
}

/// 区間の乗降駅が指定された系統に見つからないときのエラー。
fn leg_not_found(leg: &model::RouteLegRequest) -> UseCaseError {
    UseCaseError::NotFound {
        entity_type: "station in route",
        entity_id: format!(
            "{}-{} on line group {}",
            leg.from_station_id, leg.to_station_id, leg.line_group_id
        ),
    }
}

/// Positions in the full line group, before via-line filtering or sorting for deduplication.
struct RouteSegment<'a> {
    stops: &'a [&'a Station],
    from: usize,
    to: usize,
}

impl<'a> RouteSegment<'a> {
    fn between(stops: &'a [&'a Station], from_g_cd: i32, to_g_cd: i32) -> Option<Self> {
        Some(Self {
            stops,
            from: stops.iter().position(|s| s.station_g_cd == from_g_cd)?,
            to: stops.iter().position(|s| s.station_g_cd == to_g_cd)?,
        })
    }

    fn ride_allowed(&self) -> bool {
        let from = self.stops[self.from];
        if self.from == self.to || from.transport_type != TransportType::Rail {
            return true;
        }
        service_rules::manual_ride_allowed(from, self.stops[self.to], self.from < self.to)
    }

    /// The sorted set of non-passing station groups, independent of travel direction.
    fn stop_signature(&self) -> Vec<i32> {
        let range = self.from.min(self.to)..=self.from.max(self.to);
        let mut signature: Vec<i32> = self.stops[range]
            .iter()
            .filter(|s| s.pass != Some(1))
            .map(|s| s.station_g_cd)
            .collect();
        signature.sort_unstable();
        signature.dedup();
        signature
    }
}

/// A directed bus pattern serves the segment only when boarding precedes alighting.
fn forward_bus_segment_signature(
    stops: &[&Station],
    from_g_cd: i32,
    to_g_cd: i32,
) -> Option<Vec<i32>> {
    let from = stops
        .iter()
        .position(|s| s.station_g_cd == from_g_cd && s.pass != Some(1))?;
    let to = stops[from + 1..]
        .iter()
        .position(|s| s.station_g_cd == to_g_cd && s.pass != Some(1))?;
    Some(
        stops[from..=from + 1 + to]
            .iter()
            .filter(|s| s.pass != Some(1))
            .map(|s| s.station_g_cd)
            .collect(),
    )
}

/// Calculate the distance between two points on Earth using the Haversine formula.
/// Returns the distance in meters. Delegates to the shared domain implementation to
/// avoid duplicating the formula.
fn haversine_distance(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    crate::domain::arrival_estimation::haversine_distance(lat1, lon1, lat2, lon2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::gtfs::TransportType;
    use crate::model::StopCondition;

    /// Helper to create a minimal Station for testing
    fn create_test_station(
        station_cd: i32,
        station_g_cd: i32,
        line_cd: i32,
        line_group_cd: Option<i32>,
    ) -> Station {
        Station {
            station_cd,
            station_g_cd,
            station_name: format!("テスト駅{}", station_cd),
            station_name_k: format!("テストエキ{}", station_cd),
            station_name_r: Some(format!("Test Station {}", station_cd)),
            station_name_zh: None,
            station_name_ko: None,
            station_numbers: vec![],
            station_number1: Some("01".to_string()),
            station_number2: None,
            station_number3: None,
            station_number4: None,
            three_letter_code: None,
            platform_code: None,
            line_cd,
            line: None,
            lines: vec![],
            pref_cd: 13,
            post: "100-0001".to_string(),
            address: "東京都千代田区".to_string(),
            lon: 139.7671,
            lat: 35.6812,
            open_ymd: "19000101".to_string(),
            close_ymd: "99991231".to_string(),
            e_status: 0,
            e_sort: 1,
            stop_condition: StopCondition::All,
            distance: None,
            track_distance_from_previous: None,
            has_train_types: false,
            train_type: None,
            company_cd: Some(1),
            line_name: Some("テスト線".to_string()),
            line_name_k: Some("テストセン".to_string()),
            line_name_h: Some("てすとせん".to_string()),
            line_name_r: Some("Test Line".to_string()),
            line_name_zh: None,
            line_name_ko: None,
            line_color_c: Some("FF0000".to_string()),
            line_type: Some(1),
            line_symbol1: Some("T".to_string()),
            line_symbol2: None,
            line_symbol3: None,
            line_symbol4: None,
            line_symbol1_color: Some("FF0000".to_string()),
            line_symbol2_color: None,
            line_symbol3_color: None,
            line_symbol4_color: None,
            line_symbol1_shape: Some("round".to_string()),
            line_symbol2_shape: None,
            line_symbol3_shape: None,
            line_symbol4_shape: None,
            average_distance: None,
            type_id: None,
            sst_id: None,
            type_cd: None,
            line_group_cd,
            pass: None,
            type_name: None,
            type_name_k: None,
            type_name_r: None,
            type_name_zh: None,
            type_name_ko: None,
            color: None,
            direction: None,
            kind: None,
            transport_type: TransportType::Rail,
        }
    }

    /// Helper to create a minimal Line for testing
    fn create_test_line(line_cd: i32) -> Line {
        Line {
            line_cd,
            company_cd: 1,
            company: None,
            line_name: format!("テスト線{}", line_cd),
            line_name_k: format!("テストセン{}", line_cd),
            line_name_h: format!("てすとせん{}", line_cd),
            line_name_r: Some(format!("Test Line {}", line_cd)),
            line_name_zh: None,
            line_name_ko: None,
            line_color_c: Some("0000FF".to_string()),
            line_type: Some(1),
            line_symbols: vec![],
            line_symbol1: Some("L".to_string()),
            line_symbol2: Some("M".to_string()),
            line_symbol3: None,
            line_symbol4: None,
            line_symbol1_color: Some("0000FF".to_string()),
            line_symbol2_color: Some("00FF00".to_string()),
            line_symbol3_color: None,
            line_symbol4_color: None,
            line_symbol1_shape: Some("square".to_string()),
            line_symbol2_shape: Some("circle".to_string()),
            line_symbol3_shape: None,
            line_symbol4_shape: None,
            e_status: 0,
            e_sort: 1,
            average_distance: None,
            station: None,
            train_type: None,
            line_group_cd: None,
            station_cd: None,
            station_g_cd: None,
            type_cd: None,
            transport_type: TransportType::Rail,
        }
    }

    // ========================================
    // haversine_distance tests
    // ========================================

    #[test]
    fn test_haversine_distance_same_point() {
        let distance = haversine_distance(35.6812, 139.7671, 35.6812, 139.7671);
        assert!((distance - 0.0).abs() < 0.001);
    }

    #[test]
    fn test_haversine_distance_tokyo_to_osaka() {
        // Tokyo Station: 35.6812, 139.7671
        // Osaka Station: 34.7024, 135.4959
        let distance = haversine_distance(35.6812, 139.7671, 34.7024, 135.4959);
        // Expected: approximately 400km
        assert!(distance > 390_000.0 && distance < 410_000.0);
    }

    #[test]
    fn test_haversine_distance_short_distance() {
        // Two points ~100m apart
        let distance = haversine_distance(35.6812, 139.7671, 35.6820, 139.7671);
        assert!(distance > 80.0 && distance < 120.0);
    }

    #[test]
    fn test_haversine_distance_within_bus_stop_radius() {
        // Points within 300m radius
        let distance = haversine_distance(35.6812, 139.7671, 35.6835, 139.7671);
        assert!(distance <= NEARBY_BUS_STOP_RADIUS_METERS);
    }

    #[test]
    fn test_haversine_distance_outside_bus_stop_radius() {
        // Points outside 300m radius
        let distance = haversine_distance(35.6812, 139.7671, 35.6900, 139.7671);
        assert!(distance > NEARBY_BUS_STOP_RADIUS_METERS);
    }

    // ========================================
    // segment_stop_signature tests
    // ========================================

    fn segment_stop_signature(stops: &[&Station], from: i32, to: i32) -> Option<Vec<i32>> {
        RouteSegment::between(stops, from, to).map(|segment| segment.stop_signature())
    }

    /// Helper to build a route stop with a stop condition (`pass`) for a line group.
    fn create_stop(station_g_cd: i32, line_group_cd: i32, pass: Option<i32>) -> Station {
        let mut station = create_test_station(station_g_cd, station_g_cd, 1, Some(line_group_cd));
        station.pass = pass;
        station
    }

    #[test]
    fn directed_bus_patterns_match_only_their_boarding_order() {
        let ishiyama = create_stop(1, 100, Some(0));
        let rokku_minami = create_stop(2, 100, Some(0));
        let to_makomanai = [&ishiyama, &rokku_minami];
        let to_ishiyama = [&rokku_minami, &ishiyama];
        assert_eq!(
            forward_bus_segment_signature(&to_makomanai, 1, 2),
            Some(vec![1, 2])
        );
        assert_eq!(forward_bus_segment_signature(&to_ishiyama, 1, 2), None);
        assert_eq!(
            forward_bus_segment_signature(&to_ishiyama, 2, 1),
            Some(vec![2, 1])
        );
        assert_eq!(segment_stop_signature(&to_ishiyama, 1, 2), Some(vec![1, 2]));
    }

    #[test]
    fn test_segment_stop_signature_identical_stops_match() {
        // Two line groups that stop at exactly the same stations between 1 and 4.
        let local_stops = [
            create_stop(1, 100, Some(0)),
            create_stop(2, 100, Some(0)),
            create_stop(3, 100, Some(0)),
            create_stop(4, 100, Some(0)),
        ];
        let express_stops = [
            create_stop(1, 200, Some(0)),
            create_stop(2, 200, Some(0)),
            create_stop(3, 200, Some(0)),
            create_stop(4, 200, Some(0)),
        ];

        let local_refs: Vec<&Station> = local_stops.iter().collect();
        let express_refs: Vec<&Station> = express_stops.iter().collect();

        let local_sig = segment_stop_signature(&local_refs, 1, 4).unwrap();
        let express_sig = segment_stop_signature(&express_refs, 1, 4).unwrap();

        assert_eq!(local_sig, express_sig);
    }

    #[test]
    fn test_segment_stop_signature_excludes_pass_through() {
        // Station 3 is passed through (pass == 1) and must not be part of the signature.
        let stops = [
            create_stop(1, 100, Some(0)),
            create_stop(2, 100, Some(0)),
            create_stop(3, 100, Some(1)),
            create_stop(4, 100, Some(0)),
        ];
        let refs: Vec<&Station> = stops.iter().collect();

        let sig = segment_stop_signature(&refs, 1, 4).unwrap();
        assert_eq!(sig, vec![1, 2, 4]);
    }

    #[test]
    fn test_segment_stop_signature_differs_when_stops_differ() {
        // Skips station 2.
        let express_stops = [
            create_stop(1, 100, Some(0)),
            create_stop(2, 100, Some(1)),
            create_stop(3, 100, Some(0)),
            create_stop(4, 100, Some(0)),
        ];
        // Stops everywhere.
        let local_stops = [
            create_stop(1, 200, Some(0)),
            create_stop(2, 200, Some(0)),
            create_stop(3, 200, Some(0)),
            create_stop(4, 200, Some(0)),
        ];
        let express_refs: Vec<&Station> = express_stops.iter().collect();
        let local_refs: Vec<&Station> = local_stops.iter().collect();

        assert_ne!(
            segment_stop_signature(&express_refs, 1, 4).unwrap(),
            segment_stop_signature(&local_refs, 1, 4).unwrap()
        );
    }

    #[test]
    fn test_segment_stop_signature_restricted_to_segment() {
        // Differences outside the 2→3 segment must be ignored.
        let stops_a = [
            create_stop(1, 100, Some(0)),
            create_stop(2, 100, Some(0)),
            create_stop(3, 100, Some(0)),
            create_stop(4, 100, Some(0)),
        ];
        let stops_b = [
            create_stop(1, 200, Some(1)),
            create_stop(2, 200, Some(0)),
            create_stop(3, 200, Some(0)),
            create_stop(5, 200, Some(0)),
        ];
        let refs_a: Vec<&Station> = stops_a.iter().collect();
        let refs_b: Vec<&Station> = stops_b.iter().collect();

        assert_eq!(
            segment_stop_signature(&refs_a, 2, 3).unwrap(),
            segment_stop_signature(&refs_b, 2, 3).unwrap()
        );
    }

    #[test]
    fn test_segment_stop_signature_direction_independent() {
        let stops = [
            create_stop(1, 100, Some(0)),
            create_stop(2, 100, Some(0)),
            create_stop(3, 100, Some(0)),
        ];
        let refs: Vec<&Station> = stops.iter().collect();

        // Querying from 3→1 yields the same signature as 1→3.
        assert_eq!(
            segment_stop_signature(&refs, 1, 3).unwrap(),
            segment_stop_signature(&refs, 3, 1).unwrap()
        );
    }

    #[test]
    fn test_segment_stop_signature_missing_endpoint_returns_none() {
        let stops = [create_stop(1, 100, Some(0)), create_stop(2, 100, Some(0))];
        let refs: Vec<&Station> = stops.iter().collect();

        assert!(segment_stop_signature(&refs, 1, 99).is_none());
    }

    // ========================================
    // get_train_types dedup integration tests
    // ========================================

    mod get_train_types_tests {
        use super::*;
        use crate::domain::{
            entity::company::Company,
            error::DomainError,
            repository::{
                company_repository::CompanyRepository, line_repository::LineRepository,
                station_repository::StationRepository, train_type_repository::TrainTypeRepository,
            },
        };
        use crate::use_case::traits::query::QueryUseCase;

        /// Station repository whose `get_route_stops` returns different stops depending
        /// on whether `via_line_id` is set, mirroring the real query that restricts the
        /// result to the requested line.
        struct DedupMockStationRepository {
            stops_unrestricted: Vec<Station>,
            stops_via: Vec<Station>,
        }

        #[async_trait::async_trait]
        impl StationRepository for DedupMockStationRepository {
            async fn get_route_stops(
                &self,
                _: u32,
                _: u32,
                via_line_ids: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                if !via_line_ids.is_empty() {
                    Ok(self.stops_via.clone())
                } else {
                    Ok(self.stops_unrestricted.clone())
                }
            }
            async fn find_by_id(&self, _: u32) -> Result<Option<Station>, DomainError> {
                Ok(None)
            }
            async fn get_by_id_vec(&self, _: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id(
                &self,
                _: u32,
                _: Option<u32>,
                _: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec(&self, _: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec_with_group_stations(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_coordinates(
                &self,
                _: f64,
                _: f64,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_bus_stops_near_stations(
                &self,
                _: &[(u32, f64, f64)],
                _: u32,
                _: f64,
            ) -> Result<Vec<(u32, Station)>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_route_stops_by_station_cd(
                &self,
                from: u32,
                to: u32,
                via: &[u32],
                _direction_id: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                self.get_route_stops(from, to, via).await
            }
        }

        struct DedupMockLineRepository {
            lines: Vec<Line>,
        }

        #[async_trait::async_trait]
        impl LineRepository for DedupMockLineRepository {
            async fn get_by_line_group_id_vec(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(self.lines.clone())
            }
            async fn find_by_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn find_by_station_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn get_by_ids(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec_for_routes(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
        }

        struct DedupMockTrainTypeRepository {
            train_types: Vec<TrainType>,
        }

        #[async_trait::async_trait]
        impl TrainTypeRepository for DedupMockTrainTypeRepository {
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(self.train_types.clone())
            }
            async fn find_by_line_group_id_and_line_id(
                &self,
                _: u32,
                _: u32,
            ) -> Result<Option<TrainType>, DomainError> {
                Ok(None)
            }
            async fn find_by_line_group_id_and_line_id_vec(
                &self,
                _: &[(u32, u32)],
            ) -> Result<std::collections::HashMap<(u32, u32), TrainType>, DomainError> {
                Ok(std::collections::HashMap::new())
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id_vec(
                &self,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_types_by_station_id_vec(
                &self,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
        }

        struct DedupMockCompanyRepository;

        #[async_trait::async_trait]
        impl CompanyRepository for DedupMockCompanyRepository {
            async fn find_by_id_vec(&self, _: &[u32]) -> Result<Vec<Company>, DomainError> {
                Ok(vec![])
            }
        }

        /// Build a train type bound to a line group (type_cd unique per group).
        fn create_train_type(line_group_cd: i32) -> TrainType {
            create_train_type_with_kind(line_group_cd, 0)
        }

        /// Build a train type bound to a line group with an explicit `kind`.
        fn create_train_type_with_kind(line_group_cd: i32, kind: i32) -> TrainType {
            TrainType::new(
                Some(line_group_cd),
                None,
                Some(line_group_cd),
                Some(line_group_cd),
                Some(0),
                format!("種別{line_group_cd}"),
                format!("シュベツ{line_group_cd}"),
                None,
                None,
                None,
                "#000000".to_string(),
                Some(0),
                Some(kind),
            )
        }

        /// Build a line bound to a line group.
        fn create_line_for_group(line_group_cd: i32) -> Line {
            let mut line = create_test_line(line_group_cd);
            line.line_group_cd = Some(line_group_cd);
            line.type_cd = Some(line_group_cd);
            line
        }

        fn build_interactor(
            stops_unrestricted: Vec<Station>,
            stops_via: Vec<Station>,
            train_types: Vec<TrainType>,
            lines: Vec<Line>,
        ) -> QueryInteractor<
            DedupMockStationRepository,
            DedupMockLineRepository,
            DedupMockTrainTypeRepository,
            DedupMockCompanyRepository,
        > {
            QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: DedupMockStationRepository {
                    stops_unrestricted,
                    stops_via,
                },
                line_repository: DedupMockLineRepository { lines },
                train_type_repository: DedupMockTrainTypeRepository { train_types },
                company_repository: DedupMockCompanyRepository,
            }
        }

        /// Full route stops (stations 1..=4) for the three line groups used in the tests.
        /// Line groups 100 and 200 stop at every station (identical pattern); 300 passes
        /// through station 2, giving it a distinct stopping pattern.
        fn full_route_stops() -> Vec<Station> {
            vec![
                create_stop(1, 100, Some(0)),
                create_stop(2, 100, Some(0)),
                create_stop(3, 100, Some(0)),
                create_stop(4, 100, Some(0)),
                create_stop(1, 200, Some(0)),
                create_stop(2, 200, Some(0)),
                create_stop(3, 200, Some(0)),
                create_stop(4, 200, Some(0)),
                create_stop(1, 300, Some(0)),
                create_stop(2, 300, Some(1)),
                create_stop(3, 300, Some(0)),
                create_stop(4, 300, Some(0)),
            ]
        }

        fn line_group_cds(train_types: &[TrainType]) -> Vec<i32> {
            let mut cds: Vec<i32> = train_types
                .iter()
                .filter_map(|tt| tt.line_group_cd)
                .collect();
            cds.sort_unstable();
            cds
        }

        #[tokio::test]
        async fn restricted_type_does_not_hide_an_equivalent_service_with_via_line() {
            // Only the unrestricted stop list contains the pickup-only destination.
            let mut destination = create_stop(1130210, 216, Some(0));
            destination.type_cd = Some(405);
            let origins = vec![
                create_stop(2200701, 216, Some(0)),
                create_stop(2200701, 300, Some(0)),
            ];
            let mut stops = origins.clone();
            stops.extend([destination, create_stop(1130210, 300, Some(0))]);
            let mut liner = create_train_type(216);
            liner.type_cd = Some(405);
            let interactor =
                build_interactor(stops, origins, vec![liner, create_train_type(300)], vec![]);

            let types = interactor
                .get_train_types(2200701, 1130210, Some(99))
                .await
                .unwrap();
            assert_eq!(line_group_cds(&types), vec![300]);
        }

        #[tokio::test]
        async fn test_get_train_types_dedupes_identical_segment_stops() {
            // 100 and 200 share the same stops over the segment → collapse to one (100,
            // the first encountered). 300 has a different stopping pattern → kept.
            let interactor = build_interactor(
                full_route_stops(),
                vec![],
                vec![
                    create_train_type(100),
                    create_train_type(200),
                    create_train_type(300),
                ],
                vec![
                    create_line_for_group(100),
                    create_line_for_group(200),
                    create_line_for_group(300),
                ],
            );

            let result = interactor.get_train_types(1, 4, None).await.unwrap();

            assert_eq!(result.len(), 2);
            assert_eq!(line_group_cds(&result), vec![100, 300]);
        }

        #[tokio::test]
        async fn test_get_train_types_dedupes_with_via_line_id() {
            // With via_line_id set, the primary stops are restricted to stations 1 and 2
            // (station 4, the `to` endpoint, is missing). If dedup used these restricted
            // stops the signature could not be computed and both 100 and 200 would be
            // kept. The unrestricted re-fetch must keep dedup working → 100 and 200
            // collapse, leaving 100 and 300.
            let restricted_stops = vec![
                create_stop(1, 100, Some(0)),
                create_stop(2, 100, Some(0)),
                create_stop(1, 200, Some(0)),
                create_stop(2, 200, Some(0)),
                create_stop(1, 300, Some(0)),
                create_stop(2, 300, Some(1)),
            ];

            let interactor = build_interactor(
                full_route_stops(),
                restricted_stops,
                vec![
                    create_train_type(100),
                    create_train_type(200),
                    create_train_type(300),
                ],
                vec![
                    create_line_for_group(100),
                    create_line_for_group(200),
                    create_line_for_group(300),
                ],
            );

            let result = interactor.get_train_types(1, 4, Some(99)).await.unwrap();

            assert_eq!(result.len(), 2);
            assert_eq!(line_group_cds(&result), vec![100, 300]);
        }

        #[tokio::test]
        async fn test_get_train_types_keeps_both_when_kind_differs() {
            // 100 (limited express, kind=4) and 200 (local, kind=0) stop at exactly the
            // same stations over the segment but have different kinds, so they are distinct
            // services and both must be kept. 300 has a distinct stopping pattern → kept.
            let interactor = build_interactor(
                full_route_stops(),
                vec![],
                vec![
                    create_train_type_with_kind(100, 4),
                    create_train_type_with_kind(200, 0),
                    create_train_type_with_kind(300, 0),
                ],
                vec![
                    create_line_for_group(100),
                    create_line_for_group(200),
                    create_line_for_group(300),
                ],
            );

            let result = interactor.get_train_types(1, 4, None).await.unwrap();

            assert_eq!(result.len(), 3);
            assert_eq!(line_group_cds(&result), vec![100, 200, 300]);
        }

        #[tokio::test]
        async fn test_get_train_types_dedupes_identical_stops_and_kind() {
            // When the stops AND the kind are identical, the first encountered survives
            // (here 100), matching the pre-existing "keep first" behavior.
            let interactor = build_interactor(
                full_route_stops(),
                vec![],
                vec![
                    create_train_type_with_kind(100, 2),
                    create_train_type_with_kind(200, 2),
                    create_train_type_with_kind(300, 0),
                ],
                vec![
                    create_line_for_group(100),
                    create_line_for_group(200),
                    create_line_for_group(300),
                ],
            );

            let result = interactor.get_train_types(1, 4, None).await.unwrap();

            assert_eq!(result.len(), 2);
            assert_eq!(line_group_cds(&result), vec![100, 300]);
        }

        /// Build a stop on a given line group with explicit coordinates, line, and pass.
        fn create_geo_stop(
            station_g_cd: i32,
            line_cd: i32,
            line_group_cd: i32,
            lat: f64,
            lon: f64,
            pass: Option<i32>,
        ) -> Station {
            let mut station =
                create_test_station(station_g_cd, station_g_cd, line_cd, Some(line_group_cd));
            station.lat = lat;
            station.lon = lon;
            station.pass = pass;
            station
        }

        #[tokio::test]
        async fn test_estimate_route_arrival_times_through_service_and_pass() {
            // 単一 line_group_cd の経路。途中で line_cd が 100→200 に変わる直通サービス。
            // 緯度方向に約 1.78km 間隔で 4 駅。3 駅目を通過にする。
            let stops = vec![
                create_geo_stop(1, 100, 500, 35.000, 139.0, Some(0)),
                create_geo_stop(2, 100, 500, 35.016, 139.0, Some(0)),
                create_geo_stop(3, 200, 500, 35.032, 139.0, Some(1)), // 通過
                create_geo_stop(4, 200, 500, 35.048, 139.0, Some(0)),
            ];

            let interactor = build_interactor(stops, vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(1, 4, &[], None)
                .await
                .unwrap();

            assert_eq!(est.len(), 4);
            // 始点は 0 分。
            assert!((est[0].cumulative_minutes - 0.0).abs() < 1e-9);
            // 通過駅は stops_here=false、その他は停車。
            assert!(est[0].stops_here && est[1].stops_here && est[3].stops_here);
            assert!(!est[2].stops_here);
            // 累積到着時間は単調増加。
            assert!(est[1].cumulative_minutes > est[0].cumulative_minutes);
            assert!(est[2].cumulative_minutes > est[1].cumulative_minutes);
            assert!(est[3].cumulative_minutes > est[2].cumulative_minutes);
            // 全駅が同一経路(line_group_cd=500)に属する。
            assert!(est.iter().all(|e| e.line_group_cd == Some(500)));
        }

        #[tokio::test]
        async fn test_estimate_route_arrival_times_multiple_candidates_filtered_and_ordered() {
            // 候補経路が 3 つ返るケース:
            // - group 500 / 600 は始点(g_cd=1)・終点(g_cd=4)を含む → 対象
            // - group 700 は無関係な駅(g_cd=5,6)のみ → get_routes 同様に除外される
            let stops = vec![
                // group 600(あえて 500 より先に積み、連結順が走査順ではなく
                // line_group_cd 昇順で決定的になることを確認する)
                create_geo_stop(1, 100, 600, 35.000, 139.0, Some(0)),
                create_geo_stop(4, 100, 600, 35.048, 139.0, Some(0)),
                // group 500
                create_geo_stop(1, 100, 500, 35.000, 139.0, Some(0)),
                create_geo_stop(4, 100, 500, 35.048, 139.0, Some(0)),
                // group 700(始点・終点を含まない → 除外）
                create_geo_stop(5, 100, 700, 35.100, 139.0, Some(0)),
                create_geo_stop(6, 100, 700, 35.116, 139.0, Some(0)),
            ];

            let interactor = build_interactor(stops, vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(1, 4, &[], None)
                .await
                .unwrap();

            // 700 は除外、500 と 600 の各 2 駅で計 4 件。
            assert_eq!(est.len(), 4);
            // 連結順は line_group_cd 昇順(BTreeMap)で決定的: 500 → 600。
            let groups: Vec<Option<i32>> = est.iter().map(|e| e.line_group_cd).collect();
            assert_eq!(groups, vec![Some(500), Some(500), Some(600), Some(600)]);
            // 除外された 700 の駅は含まれない。
            assert!(est
                .iter()
                .all(|e| e.station_g_cd != 5 && e.station_g_cd != 6));
            // 各経路の始点は 0 分から始まる。
            assert!((est[0].cumulative_minutes - 0.0).abs() < 1e-9);
            assert!((est[2].cumulative_minutes - 0.0).abs() < 1e-9);
        }

        #[tokio::test]
        async fn test_estimate_route_arrival_times_excludes_stations_outside_requested_range() {
            // station_cd(101-105)と station_g_cd(1-5)をあえて別値にし、ルックアップが
            // station_cd を正しく参照していることを検証できるようにする。
            let make_stop = |station_cd: i32, station_g_cd: i32, lat: f64, lon: f64| {
                let mut station = create_test_station(station_cd, station_g_cd, 100, Some(500));
                station.lat = lat;
                station.lon = lon;
                station.pass = Some(0);
                station
            };

            // 同一 line_group_cd に、要求範囲(station_cd=102〜104)の外側の駅
            // (station_cd=101, 105)も含まれるケース。範囲外の駅は結果に含まれてはならない。
            let stops = vec![
                make_stop(101, 1, 35.000, 139.0),
                make_stop(102, 2, 35.016, 139.0),
                make_stop(103, 3, 35.032, 139.0),
                make_stop(104, 4, 35.048, 139.0),
                make_stop(105, 5, 35.064, 139.0),
            ];

            let interactor = build_interactor(stops, vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(102, 104, &[], None)
                .await
                .unwrap();

            // 範囲内の station_g_cd=2,3,4 の 3 駅のみが返る。
            assert_eq!(est.len(), 3);
            assert_eq!(
                est.iter().map(|e| e.station_g_cd).collect::<Vec<_>>(),
                vec![2, 3, 4]
            );
            // 範囲外の駅(g_cd=1, 5)は含まれない。
            assert!(est
                .iter()
                .all(|e| e.station_g_cd != 1 && e.station_g_cd != 5));
            // 区間の始点は 0 分から始まる。
            assert!((est[0].cumulative_minutes - 0.0).abs() < 1e-9);
        }

        #[tokio::test]
        async fn test_estimate_route_arrival_times_reversed_range_with_direction_id() {
            // direction_id が指定されていても(=is_none() ガードを通らなくても)、
            // 範囲外の駅は除外され、fi > ti の場合は from→to 順に反転される。
            let stops = vec![
                create_geo_stop(1, 100, 500, 35.000, 139.0, Some(0)),
                create_geo_stop(2, 100, 500, 35.016, 139.0, Some(0)),
                create_geo_stop(3, 100, 500, 35.032, 139.0, Some(0)),
                create_geo_stop(4, 100, 500, 35.048, 139.0, Some(0)),
                create_geo_stop(5, 100, 500, 35.064, 139.0, Some(0)),
            ];

            let interactor = build_interactor(stops, vec![], vec![], vec![]);
            // from=4, to=2: リスト内では from が to より後ろに現れる。
            let est = interactor
                .estimate_route_arrival_times(4, 2, &[], Some(1))
                .await
                .unwrap();

            assert_eq!(est.len(), 3);
            // from(4) → to(2) の順に並び、範囲外の 1,5 は含まれない。
            assert_eq!(
                est.iter().map(|e| e.station_g_cd).collect::<Vec<_>>(),
                vec![4, 3, 2]
            );
            assert!((est[0].cumulative_minutes - 0.0).abs() < 1e-9);
        }

        /// 半径約 1.1km の円周上に等間隔で並ぶ n 駅の環状経路(g_cd は 1..=n)。
        fn ring_stops(n: usize, line_group_cd: i32) -> Vec<Station> {
            (0..n)
                .map(|i| {
                    let theta = 2.0 * std::f64::consts::PI * i as f64 / n as f64;
                    let lat = 35.0 + 0.01 * theta.cos();
                    let lon = 139.0 + 0.01 * theta.sin() / 35.0_f64.to_radians().cos();
                    create_geo_stop(i as i32 + 1, 100, line_group_cd, lat, lon, Some(0))
                })
                .collect()
        }

        #[tokio::test]
        async fn test_estimate_route_arrival_times_circular_wraps_seam() {
            // 環状経路で direction_id 指定あり: 格納順の継ぎ目(末尾→先頭)を
            // 跨ぐ乗車では、逆側の弧に反転せずシームをラップして進む。
            let interactor = build_interactor(ring_stops(8, 500), vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(7, 2, &[], Some(0))
                .await
                .unwrap();

            // 7 → 8 → (シーム) → 1 → 2 の 4 駅。修正前は 2〜7 の逆順 6 駅が返っていた。
            assert_eq!(
                est.iter().map(|e| e.station_g_cd).collect::<Vec<_>>(),
                vec![7, 8, 1, 2]
            );
            assert!((est[0].cumulative_minutes - 0.0).abs() < 1e-9);
            assert!(est
                .windows(2)
                .all(|w| w[1].cumulative_minutes > w[0].cumulative_minutes));
        }

        #[tokio::test]
        async fn test_estimate_route_arrival_times_circular_shorter_arc_without_direction_id() {
            // 環状経路で direction_id 未指定: 継ぎ目を挟んだ近接ペアには
            // 遠回りの弧ではなく短い方の弧を返す。
            let interactor = build_interactor(ring_stops(8, 500), vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(8, 2, &[], None)
                .await
                .unwrap();

            // 8 → (シーム) → 1 → 2 の 3 駅(逆方向だと 7 駅の遠回り)。
            assert_eq!(
                est.iter().map(|e| e.station_g_cd).collect::<Vec<_>>(),
                vec![8, 1, 2]
            );
            assert!((est[0].cumulative_minutes - 0.0).abs() < 1e-9);
        }

        /// 都営大江戸線の実データ(修正後CSV)を e_sort 順に再現する。
        /// 都庁前は環状部始端(9930100)と放射部側(9930101)の2レコード。
        fn oedo_stops() -> Vec<Station> {
            let data: Vec<(i32, f64, f64)> = vec![
                (9930100, 35.690551, 139.69257),    // 都庁前(A)
                (9930102, 35.693315, 139.699155),   // 新宿西口
                (9930103, 35.69792, 139.707549),    // 東新宿
                (9930104, 35.699218, 139.718184),   // 若松河田
                (9930105, 35.699518, 139.725027),   // 牛込柳町
                (9930106, 35.700851, 139.735802),   // 牛込神楽坂
                (9930107, 35.702927, 139.744999),   // 飯田橋
                (9930108, 35.709598, 139.75325),    // 春日
                (9930109, 35.707462, 139.760095),   // 本郷三丁目
                (9930110, 35.707893, 139.774332),   // 上野御徒町
                (9930111, 35.707045, 139.781958),   // 新御徒町
                (9930112, 35.703236, 139.790931),   // 蔵前
                (9930113, 35.696881, 139.797421),   // 両国
                (9930114, 35.68796, 139.797042),    // 森下
                (9930115, 35.682105, 139.798851),   // 清澄白河
                (9930116, 35.671851, 139.796209),   // 門前仲町
                (9930117, 35.664871, 139.784233),   // 月島
                (9930118, 35.658507, 139.776442),   // 勝どき
                (9930119, 35.664895, 139.766915),   // 築地市場
                (9930120, 35.663703, 139.760642),   // 汐留
                (9930121, 35.656785, 139.75466),    // 大門
                (9930122, 35.655007, 139.743642),   // 赤羽橋
                (9930123, 35.656503, 139.736116),   // 麻布十番
                (9930124, 35.663921, 139.731567),   // 六本木
                (9930125, 35.672929, 139.72396),    // 青山一丁目
                (9930126, 35.679831, 139.714932),   // 国立競技場
                (9930127, 35.683218, 139.701666),   // 代々木
                (9930128, 35.68869, 139.698812),    // 新宿
                (9930101, 35.690551, 139.69257),    // 都庁前(B)
                (9930129, 35.689798, 139.684304),   // 西新宿五丁目
                (9930130, 35.69709, 139.682279),    // 中野坂上
                (9930131, 35.706891, 139.682987),   // 東中野
                (9930132, 35.714035, 139.686356),   // 中井
                (9930133, 35.723608, 139.683303),   // 落合南長崎
                (9930134, 35.732538, 139.670653),   // 新江古田
                (9930135, 35.737404, 139.65477),    // 練馬
                (9930136, 35.7416331, 139.6491014), // 豊島園
                (9930137, 35.751452, 139.640236),   // 練馬春日町
                (9930138, 35.758526, 139.628603),   // 光が丘
            ];
            data.iter()
                .enumerate()
                .map(|(i, &(cd, lat, lon))| {
                    let mut s = create_test_station(cd, 9930100, 99301, Some(9930100));
                    s.lat = lat;
                    s.lon = lon;
                    s.e_sort = 9930101 + i as i32;
                    s.line_type = Some(3);
                    s.average_distance = Some(1066.83815);
                    s.pass = Some(0);
                    s
                })
                .collect()
        }

        /// 都営大江戸線の「6の字」経路で、放射部⇔環状部を跨ぐ乗車の推定に
        /// 都庁前(9930101)が正しく含まれることを検証する。
        ///
        /// 都庁前は環状部始端(9930100)と放射部接続側(9930101)の2レコードで表現
        /// されるため、並び順が「…新宿→都庁前(9930101)→西新宿五丁目…」から
        /// 崩れると、新宿⇔放射部を跨ぐ区間のスライスから都庁前が丸ごと欠落し、
        /// 全駅のETAが一駅分(約1.5〜2分)短くなる退行が起きる(#1589で発生、
        /// #1595 のデータ修正で解消)。データ側の並びは data_validator が守るが、
        /// スライスロジック側の退行もここで検知する。
        #[tokio::test]
        async fn test_estimate_route_arrival_times_oedo_radial_loop_crossing() {
            // 新宿(9930128)→光が丘(9930138): 都庁前(9930101)を跨ぐ放射部方面の乗車。
            let interactor = build_interactor(oedo_stops(), vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(9930128, 9930138, &[], None)
                .await
                .unwrap();

            let sequence: Vec<i32> = est.iter().map(|e| e.station_cd).collect();
            assert_eq!(
                sequence,
                vec![
                    9930128, // 新宿
                    9930101, // 都庁前
                    9930129, // 西新宿五丁目
                    9930130, // 中野坂上
                    9930131, // 東中野
                    9930132, // 中井
                    9930133, // 落合南長崎
                    9930134, // 新江古田
                    9930135, // 練馬
                    9930136, // 豊島園
                    9930137, // 練馬春日町
                    9930138, // 光が丘
                ],
                "都庁前(9930101)が新宿の直後に含まれること"
            );
            assert!(est
                .windows(2)
                .all(|w| w[1].cumulative_minutes > w[0].cumulative_minutes));
            // 実所要時間は約24分。都庁前が欠落すると約22分に縮む。
            let total = est.last().unwrap().cumulative_minutes;
            assert!((22.5..26.0).contains(&total), "got {total}");
        }

        /// 東京メトロ半蔵門線の実データ(e_sort 順・実座標)。全駅各駅停車。
        /// 東急田園都市線からの直通急行も半蔵門線内は各駅停車になる。
        fn hanzomon_stops(kind: Option<i32>) -> Vec<Station> {
            let data: Vec<(i32, f64, f64)> = vec![
                (2800801, 35.659066, 139.701),    // 渋谷
                (2800802, 35.665247, 139.712314), // 表参道
                (2800803, 35.672765, 139.724159), // 青山一丁目
                (2800804, 35.678757, 139.740258), // 永田町
                (2800805, 35.685703, 139.74163),  // 半蔵門
                (2800806, 35.695589, 139.751948), // 九段下
                (2800807, 35.695966, 139.757606), // 神保町
                (2800808, 35.68686, 139.764107),  // 大手町
                (2800809, 35.684908, 139.773147), // 三越前
                (2800810, 35.682683, 139.785377), // 水天宮前
                (2800811, 35.682105, 139.798851), // 清澄白河
                (2800814, 35.689073, 139.815681), // 住吉
                (2800812, 35.697578, 139.814941), // 錦糸町
                (2800813, 35.710702, 139.812935), // 押上
            ];
            data.iter()
                .enumerate()
                .map(|(i, &(cd, lat, lon))| {
                    let mut s = create_test_station(cd, cd, 28008, Some(2800800));
                    s.lat = lat;
                    s.lon = lon;
                    s.e_sort = 2800801 + i as i32;
                    s.line_type = Some(3);
                    s.average_distance = Some(1283.41956);
                    s.pass = Some(0);
                    s.kind = kind;
                    s
                })
                .collect()
        }

        /// 直通急行の線内各駅停車の回帰テスト。
        /// 半蔵門線内は急行(Express)でも全駅に停車するため、経路スライス内に
        /// 通過駅が無ければ各停と同じ推定になること。修正前は種別倍率(×1.15)が
        /// 掛かり駅間別較正も外れて短く推定されていた。実際の所要時間との比較は
        /// 本番と同じデータで測る所要時間のベンチマーク (travel_times/cases.csv) で行う。
        #[tokio::test]
        async fn test_estimate_route_arrival_times_through_express_all_stops_matches_local() {
            let default_kind = Some(model::TrainTypeKind::Default as i32);
            let local = build_interactor(hanzomon_stops(default_kind), vec![], vec![], vec![]);
            let local_est = local
                .estimate_route_arrival_times(2800813, 2800807, &[], None)
                .await
                .unwrap();

            let express_kind = Some(model::TrainTypeKind::Express as i32);
            let express = build_interactor(hanzomon_stops(express_kind), vec![], vec![], vec![]);
            let express_est = express
                .estimate_route_arrival_times(2800813, 2800807, &[], None)
                .await
                .unwrap();

            assert_eq!(local_est.len(), 8);
            assert_eq!(express_est.len(), 8);
            for (e, l) in express_est.iter().zip(local_est.iter()) {
                assert!(
                    (e.cumulative_minutes - l.cumulative_minutes).abs() < 1e-9,
                    "express {} != local {}",
                    e.cumulative_minutes,
                    l.cumulative_minutes
                );
            }
        }

        /// 環状部南側(河川横断の急勾配・急曲線区間)の駅間別較正の回帰テスト。
        /// 路線一様速度(70km/h)では実16分に対し約14.7分と -8% に過小評価される。
        /// GTFS 実ダイヤ由来の駅間別較正(segment_speed_table)で ±5% 以内に入る。
        #[tokio::test]
        async fn test_estimate_route_arrival_times_oedo_kiyosumi_to_akabanebashi() {
            // 清澄白河(9930115)→赤羽橋(9930122): 実所要時間 16分。
            let interactor = build_interactor(oedo_stops(), vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(9930115, 9930122, &[], None)
                .await
                .unwrap();

            assert_eq!(est.len(), 8);
            assert_eq!(est.first().unwrap().station_cd, 9930115);
            assert_eq!(est.last().unwrap().station_cd, 9930122);
            let total = est.last().unwrap().cumulative_minutes;
            assert!((15.0..17.0).contains(&total), "got {total}");
        }

        #[tokio::test]
        async fn test_estimate_route_arrival_times_oedo_hikarigaoka_to_tochomae() {
            // 光が丘(9930138)→都庁前(9930101): 放射部の全区間。実所要時間は約22分。
            let interactor = build_interactor(oedo_stops(), vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(9930138, 9930101, &[], None)
                .await
                .unwrap();

            assert_eq!(est.len(), 11);
            assert_eq!(est.first().unwrap().station_cd, 9930138);
            assert_eq!(est.last().unwrap().station_cd, 9930101);
            let total = est.last().unwrap().cumulative_minutes;
            assert!((20.0..24.0).contains(&total), "got {total}");
        }

        #[tokio::test]
        async fn test_estimate_route_arrival_times_circular_closed_loop_dedups_endpoint() {
            // 先頭駅が末尾にも重複格納された「閉じた」環状データ(ポートライナー等)。
            // 重複終端を除いた上で環状と判定され、継ぎ目をラップした弧が返る
            // (閉じ駅が二重に現れない)。
            let mut stops = ring_stops(8, 500);
            let mut closing = stops[0].clone();
            closing.e_sort = 9;
            stops.push(closing);

            let interactor = build_interactor(stops, vec![], vec![], vec![]);
            let est = interactor
                .estimate_route_arrival_times(7, 2, &[], Some(0))
                .await
                .unwrap();

            assert_eq!(
                est.iter().map(|e| e.station_g_cd).collect::<Vec<_>>(),
                vec![7, 8, 1, 2]
            );
            assert!((est[0].cumulative_minutes - 0.0).abs() < 1e-9);
            assert!(est
                .windows(2)
                .all(|w| w[1].cumulative_minutes > w[0].cumulative_minutes));
        }
    }

    // ========================================
    // build_route_tree_map tests
    // ========================================

    mod build_route_tree_map_tests {
        use super::*;
        use crate::domain::{
            error::DomainError,
            repository::{
                company_repository::CompanyRepository, line_repository::LineRepository,
                station_repository::StationRepository, train_type_repository::TrainTypeRepository,
            },
        };

        // Mock repositories for testing
        struct MockStationRepository;
        struct MockLineRepository;
        struct MockTrainTypeRepository;
        struct MockCompanyRepository;

        #[async_trait::async_trait]
        impl StationRepository for MockStationRepository {
            async fn find_by_id(&self, _: u32) -> Result<Option<Station>, DomainError> {
                Ok(None)
            }
            async fn get_by_id_vec(&self, _: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id(
                &self,
                _: u32,
                _: Option<u32>,
                _: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec(&self, _: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec_with_group_stations(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_coordinates(
                &self,
                _: f64,
                _: f64,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_bus_stops_near_stations(
                &self,
                _: &[(u32, f64, f64)],
                _: u32,
                _: f64,
            ) -> Result<Vec<(u32, Station)>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_route_stops(
                &self,
                _: u32,
                _: u32,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_route_stops_by_station_cd(
                &self,
                _: u32,
                _: u32,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
        }

        #[async_trait::async_trait]
        impl LineRepository for MockLineRepository {
            async fn find_by_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn find_by_station_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn get_by_ids(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec_for_routes(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
        }

        #[async_trait::async_trait]
        impl TrainTypeRepository for MockTrainTypeRepository {
            async fn find_by_line_group_id_and_line_id(
                &self,
                _: u32,
                _: u32,
            ) -> Result<Option<TrainType>, DomainError> {
                Ok(None)
            }
            async fn find_by_line_group_id_and_line_id_vec(
                &self,
                _: &[(u32, u32)],
            ) -> Result<std::collections::HashMap<(u32, u32), TrainType>, DomainError> {
                Ok(std::collections::HashMap::new())
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id_vec(
                &self,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_types_by_station_id_vec(
                &self,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
        }

        #[async_trait::async_trait]
        impl CompanyRepository for MockCompanyRepository {
            async fn find_by_id_vec(&self, _: &[u32]) -> Result<Vec<Company>, DomainError> {
                Ok(vec![])
            }
        }

        fn create_interactor() -> QueryInteractor<
            MockStationRepository,
            MockLineRepository,
            MockTrainTypeRepository,
            MockCompanyRepository,
        > {
            QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: MockStationRepository,
                line_repository: MockLineRepository,
                train_type_repository: MockTrainTypeRepository,
                company_repository: MockCompanyRepository,
            }
        }

        #[test]
        fn test_build_route_tree_map_empty() {
            let interactor = create_interactor();
            let stops: Vec<Station> = vec![];
            let result = interactor.build_route_tree_map(&stops);
            assert!(result.is_empty());
        }

        #[test]
        fn test_build_route_tree_map_groups_by_line_group_cd() {
            let interactor = create_interactor();
            let stops = vec![
                create_test_station(1, 1, 100, Some(1000)),
                create_test_station(2, 2, 100, Some(1000)),
                create_test_station(3, 3, 200, Some(2000)),
            ];
            let result = interactor.build_route_tree_map(&stops);

            assert_eq!(result.len(), 2);
            assert_eq!(result.get(&1000).unwrap().len(), 2);
            assert_eq!(result.get(&2000).unwrap().len(), 1);
        }

        #[test]
        fn test_build_route_tree_map_skips_stops_without_line_group() {
            let interactor = create_interactor();
            let stops = vec![
                create_test_station(1, 1, 100, None),
                create_test_station(2, 2, 100, Some(1000)),
            ];

            let result = interactor.build_route_tree_map(&stops);

            // 系統に属さない駅は経路候補にならないので落とす
            assert_eq!(result.len(), 1);
            assert_eq!(result[&1000].len(), 1);
            assert_eq!(result[&1000][0].station_cd, 2);
        }

        #[test]
        fn test_build_route_tree_map_returns_references() {
            let interactor = create_interactor();
            let stops = vec![create_test_station(1, 1, 100, Some(1000))];
            let result = interactor.build_route_tree_map(&stops);

            // Verify that the result contains references to the original stations
            let grouped_stops = result.get(&1000).unwrap();
            assert_eq!(grouped_stops[0].station_cd, 1);
            // Verify it's a reference by checking pointer equality
            assert!(std::ptr::eq(grouped_stops[0], &stops[0]));
        }

        // ========================================
        // get_station_numbers tests
        // ========================================

        // Exercise the canonical CSVs through the same numbering/symbol helpers used
        // when enriching both the current station and its transfer lines (#1654).
        #[test]
        fn test_issue_1654_canonical_line_symbols_and_station_numbers() {
            fn records(data: &str) -> Vec<std::collections::HashMap<String, String>> {
                let mut reader = csv::Reader::from_reader(data.as_bytes());
                let headers = reader.headers().unwrap().clone();
                reader
                    .records()
                    .map(|row| {
                        let row = row.unwrap();
                        headers
                            .iter()
                            .zip(row.iter())
                            .map(|(key, value)| (key.to_string(), value.to_string()))
                            .collect()
                    })
                    .collect()
            }
            let lines = records(include_str!("../../../../data/2!lines.csv"));
            let stations = records(include_str!("../../../../data/3!stations.csv"));
            let interactor = create_interactor();
            for (line_cd, expected_symbol, expected_shape) in [
                (30016, "KG", "HALF_SQUARE"),
                (28010, "F", "ROUND"),
                (99303, "I", "ROUND"),
                (11320, "JJ", "SQUARE"),
                (99907, "N", "ROUND"),
                (23001, "KS", "KEISEI"),
                (11313, "JB", "SQUARE"),
            ] {
                let row = lines
                    .iter()
                    .find(|r| r["line_cd"] == line_cd.to_string())
                    .unwrap();
                let mut line = create_test_line(line_cd);
                line.line_symbol1 = Some(row["line_symbol1"].clone());
                line.line_symbol1_color = Some(row["line_symbol1_color"].clone());
                line.line_symbol1_shape = Some(row["line_symbol1_shape"].clone());
                let symbols = interactor.get_line_symbols(&line);
                assert_eq!(symbols[0].symbol, expected_symbol, "line {line_cd}");
                assert_eq!(symbols[0].shape, expected_shape, "line {line_cd}");
            }
            for (station_cd, expected) in [
                (3001601, "IY-17"),
                (3001602, "KG-01"),
                (3001618, "NH-60"),
                (1132004, "JJ-04"),
                (1132005, "JJ-05"),
                (9990718, "N-18"),
                (9990503, "K-11"),
                (1190231, "JA-00"),
                (1190301, "JB-00"),
                (1190812, "JC-00"),
                (1190230, "JA-01"),
                (1190302, "JB-01"),
                (1190811, "JC-01"),
            ] {
                let row = stations
                    .iter()
                    .find(|r| r["station_cd"] == station_cd.to_string())
                    .unwrap();
                let line = lines
                    .iter()
                    .find(|l| l["line_cd"] == row["line_cd"])
                    .unwrap();
                let mut station = create_test_station(
                    station_cd,
                    row["station_g_cd"].parse().unwrap(),
                    row["line_cd"].parse().unwrap(),
                    None,
                );
                let optional = |row: &std::collections::HashMap<String, String>, key: &str| {
                    let value = &row[key];
                    (!value.is_empty()).then(|| value.clone())
                };
                station.station_number1 = optional(row, "station_number1");
                station.station_number2 = optional(row, "station_number2");
                station.station_number3 = optional(row, "station_number3");
                station.station_number4 = optional(row, "station_number4");
                station.line_symbol1 = optional(line, "line_symbol1");
                station.line_symbol2 = optional(line, "line_symbol2");
                station.line_symbol3 = optional(line, "line_symbol3");
                station.line_symbol4 = optional(line, "line_symbol4");
                station.line_symbol1_color = optional(line, "line_symbol1_color");
                station.line_symbol1_shape = optional(line, "line_symbol1_shape");
                let numbers = interactor.get_station_numbers(&station);
                assert_eq!(numbers.len(), 1, "station {station_cd}");
                assert_eq!(numbers[0].station_number, expected, "station {station_cd}");
                if matches!(station_cd, 1190231 | 1190301 | 1190812) {
                    assert_eq!(numbers[0].line_symbol, line["line_symbol1"]);
                    assert_eq!(numbers[0].line_symbol_shape, line["line_symbol1_shape"]);
                    assert_eq!(numbers[0].line_symbol_color, line["line_symbol1_color"]);
                }
            }
        }

        #[test]
        fn test_get_station_numbers_single_number() {
            let interactor = create_interactor();
            let station = create_test_station(1, 1, 100, None);
            let numbers = interactor.get_station_numbers(&station);

            assert_eq!(numbers.len(), 1);
            assert_eq!(numbers[0].station_number, "T-01");
            assert_eq!(numbers[0].line_symbol, "T");
            assert_eq!(numbers[0].line_symbol_color, "FF0000");
            assert_eq!(numbers[0].line_symbol_shape, "round");
        }

        #[test]
        fn test_get_station_numbers_multiple_numbers() {
            let interactor = create_interactor();
            let mut station = create_test_station(1, 1, 100, None);
            station.station_number2 = Some("02".to_string());
            station.line_symbol2 = Some("M".to_string());
            station.line_symbol2_color = Some("00FF00".to_string());
            station.line_symbol2_shape = Some("square".to_string());

            let numbers = interactor.get_station_numbers(&station);

            assert_eq!(numbers.len(), 2);
            assert_eq!(numbers[0].station_number, "T-01");
            assert_eq!(numbers[1].station_number, "M-02");
        }

        #[test]
        fn test_get_station_numbers_empty_when_no_numbers() {
            let interactor = create_interactor();
            let mut station = create_test_station(1, 1, 100, None);
            station.station_number1 = None;

            let numbers = interactor.get_station_numbers(&station);
            assert!(numbers.is_empty());
        }

        #[test]
        fn test_get_station_numbers_without_symbol() {
            let interactor = create_interactor();
            let mut station = create_test_station(1, 1, 100, None);
            station.line_symbol1 = None;

            let numbers = interactor.get_station_numbers(&station);

            assert_eq!(numbers.len(), 1);
            assert_eq!(numbers[0].station_number, "01");
            assert_eq!(numbers[0].line_symbol, "");
        }

        // ========================================
        // get_line_symbols tests
        // ========================================

        #[test]
        fn test_get_line_symbols_multiple_symbols() {
            let interactor = create_interactor();
            let line = create_test_line(100);
            let symbols = interactor.get_line_symbols(&line);

            assert_eq!(symbols.len(), 2);
            assert_eq!(symbols[0].symbol, "L");
            assert_eq!(symbols[0].color, "0000FF");
            assert_eq!(symbols[0].shape, "square");
            assert_eq!(symbols[1].symbol, "M");
            assert_eq!(symbols[1].color, "00FF00");
            assert_eq!(symbols[1].shape, "circle");
        }

        #[test]
        fn test_get_line_symbols_includes_fourth_symbol_after_empty_third() {
            let interactor = create_interactor();
            let mut line = create_test_line(11103);
            line.line_symbol3 = None;
            line.line_symbol4 = Some("S".to_string());
            line.line_symbol4_color = Some("#ED1C23".to_string());
            line.line_symbol4_shape = Some("ROUND".to_string());

            let symbols = interactor.get_line_symbols(&line);

            assert_eq!(symbols.len(), 3);
            assert_eq!(symbols[2].symbol, "S");
            assert_eq!(symbols[2].color, "#ED1C23");
            assert_eq!(symbols[2].shape, "ROUND");
        }

        #[test]
        fn test_get_line_symbols_uses_line_color_as_fallback() {
            let interactor = create_interactor();
            let mut line = create_test_line(100);
            line.line_symbol1_color = None;

            let symbols = interactor.get_line_symbols(&line);

            // First symbol should use line_color_c as fallback
            assert_eq!(symbols[0].color, "0000FF");
        }

        #[test]
        fn test_get_line_symbols_empty_when_no_symbols() {
            let interactor = create_interactor();
            let mut line = create_test_line(100);
            line.line_symbol1 = None;
            line.line_symbol2 = None;
            line.line_symbol3 = None;
            line.line_symbol4 = None;

            let symbols = interactor.get_line_symbols(&line);
            assert!(symbols.is_empty());
        }

        // ========================================
        // extract_line_from_station tests
        // ========================================

        #[test]
        fn test_extract_line_from_station() {
            let interactor = create_interactor();
            let station = create_test_station(1, 1, 100, Some(1000));
            let line = interactor.extract_line_from_station(&station);

            assert_eq!(line.line_cd, 100);
            assert_eq!(line.company_cd, 1);
            assert_eq!(line.line_name, "テスト線");
            assert_eq!(line.line_name_k, "テストセン");
            assert_eq!(line.line_color_c, Some("FF0000".to_string()));
            assert_eq!(line.line_symbol1, Some("T".to_string()));
            assert!(line.line_symbols.is_empty()); // symbols are added separately
            assert!(line.company.is_none());
            assert!(line.station.is_none());
        }

        #[test]
        fn test_extract_line_from_station_preserves_station_cd() {
            let interactor = create_interactor();
            let station = create_test_station(42, 42, 100, None);
            let line = interactor.extract_line_from_station(&station);

            assert_eq!(line.station_cd, Some(42));
            assert_eq!(line.station_g_cd, Some(42));
        }

        #[test]
        fn test_extract_line_from_station_handles_missing_optional_fields() {
            let interactor = create_interactor();
            let mut station = create_test_station(1, 1, 100, None);
            station.line_name = None;
            station.line_name_k = None;
            station.line_name_h = None;
            station.company_cd = None;

            let line = interactor.extract_line_from_station(&station);

            assert_eq!(line.line_name, "");
            assert_eq!(line.line_name_k, "");
            assert_eq!(line.line_name_h, "");
            assert_eq!(line.company_cd, 0);
        }
    }

    // ========================================
    // update_station_vec_with_attributes tests
    // ========================================

    mod update_station_vec_with_attributes_tests {
        use super::*;
        use crate::domain::{
            entity::company::Company,
            error::DomainError,
            repository::{
                company_repository::CompanyRepository, line_repository::LineRepository,
                station_repository::StationRepository, train_type_repository::TrainTypeRepository,
            },
            route_search::RouteNetwork,
        };

        /// Configurable mock station repository for testing
        struct ConfigurableMockStationRepository {
            stations_by_group: Vec<Station>,
            bus_stops: Vec<Station>,
            stations_by_line_group: Vec<Station>,
            nearby_rail_stations: HashMap<i32, Vec<Station>>,
            /// get_track_distances がどの組にも返す長さ
            track_distance: Option<f64>,
        }

        impl ConfigurableMockStationRepository {
            fn new(stations_by_group: Vec<Station>, bus_stops: Vec<Station>) -> Self {
                Self {
                    stations_by_group,
                    bus_stops,
                    stations_by_line_group: vec![],
                    nearby_rail_stations: HashMap::new(),
                    track_distance: None,
                }
            }

            fn with_line_group_stations(mut self, stations: Vec<Station>) -> Self {
                self.stations_by_line_group = stations;
                self
            }

            fn with_track_distance(mut self, distance: f64) -> Self {
                self.track_distance = Some(distance);
                self
            }
        }

        #[async_trait::async_trait]
        impl StationRepository for ConfigurableMockStationRepository {
            async fn get_route_network(&self) -> Result<std::sync::Arc<RouteNetwork>, DomainError> {
                let mut by_line_group: BTreeMap<i32, Vec<Station>> = BTreeMap::new();
                for station in &self.stations_by_line_group {
                    if let Some(line_group_id) = station.line_group_cd {
                        by_line_group
                            .entry(line_group_id)
                            .or_default()
                            .push(station.clone());
                    }
                }
                Ok(std::sync::Arc::new(RouteNetwork::build(
                    by_line_group.into_values(),
                    &EstimationParams::default(),
                )))
            }
            async fn get_track_distances(
                &self,
                pairs: &[(u32, u32)],
            ) -> Result<Vec<Option<f64>>, DomainError> {
                Ok(vec![self.track_distance; pairs.len()])
            }
            async fn get_rail_stations_near_bus_stops(
                &self,
                coords: &[(i32, f64, f64)],
                _: f64,
            ) -> Result<HashMap<i32, Vec<Station>>, DomainError> {
                Ok(coords
                    .iter()
                    .filter_map(|&(id, _, _)| {
                        Some((id, self.nearby_rail_stations.get(&id)?.clone()))
                    })
                    .collect())
            }
            async fn find_by_id(&self, _: u32) -> Result<Option<Station>, DomainError> {
                Ok(None)
            }
            async fn get_by_id_vec(&self, ids: &[u32]) -> Result<Vec<Station>, DomainError> {
                // 系統の駅から、要求された駅を 1 件ずつ返す
                let mut seen = HashSet::new();
                Ok(self
                    .stations_by_line_group
                    .iter()
                    .filter(|s| ids.contains(&(s.station_cd as u32)) && seen.insert(s.station_cd))
                    .cloned()
                    .collect())
            }
            async fn get_by_line_id(
                &self,
                _: u32,
                _: Option<u32>,
                _: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec(&self, _: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec_with_group_stations(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(self.stations_by_group.clone())
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(self.stations_by_group.clone())
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                let stations = self
                    .stations_by_group
                    .iter()
                    .map(|s| {
                        let mut s = s.clone();
                        s.line_group_cd = None;
                        s.pass = None;
                        s.sst_id = None;
                        s.type_cd = None;
                        s.type_id = None;
                        s.type_name = None;
                        s.type_name_k = None;
                        s.type_name_r = None;
                        s.type_name_zh = None;
                        s.type_name_ko = None;
                        s.color = None;
                        s.direction = None;
                        s.kind = None;
                        s.has_train_types = false;
                        s.train_type = None;
                        s
                    })
                    .collect();
                Ok(stations)
            }
            async fn get_by_coordinates(
                &self,
                _: f64,
                _: f64,
                _: Option<u32>,
                transport_type: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                // Return bus stops only when searching for Bus transport type
                if transport_type == Some(TransportType::Bus) {
                    Ok(self.bus_stops.clone())
                } else {
                    Ok(vec![])
                }
            }
            async fn get_bus_stops_near_stations(
                &self,
                coords: &[(u32, f64, f64)],
                limit_per_station: u32,
                _: f64,
            ) -> Result<Vec<(u32, Station)>, DomainError> {
                let mut result = Vec::new();
                for &(source_g_cd, lat, lon) in coords {
                    let stops = self
                        .get_by_coordinates(
                            lat,
                            lon,
                            Some(limit_per_station),
                            Some(TransportType::Bus),
                        )
                        .await?;
                    for stop in stops.into_iter().take(limit_per_station as usize) {
                        result.push((source_g_cd, stop));
                    }
                }
                Ok(result)
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, id: u32) -> Result<Vec<Station>, DomainError> {
                Ok(self
                    .stations_by_line_group
                    .iter()
                    .filter(|station| station.line_group_cd == Some(id as i32))
                    .cloned()
                    .collect())
            }
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(self.stations_by_line_group.clone())
            }
            async fn get_route_stops(
                &self,
                from_station_id: u32,
                to_station_id: u32,
                via_line_ids: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                // Worker の実装と同じく、発着の双方に通過ではない停車を持つ系統の駅を
                // 系統の並び順で返す (via 指定時はその路線の駅だけ)
                let stopping_groups = |group_id: u32| -> HashSet<i32> {
                    self.stations_by_line_group
                        .iter()
                        .filter(|s| s.station_g_cd as u32 == group_id && s.pass != Some(1))
                        .filter_map(|s| s.line_group_cd)
                        .collect()
                };
                let common: HashSet<i32> = stopping_groups(from_station_id)
                    .intersection(&stopping_groups(to_station_id))
                    .copied()
                    .collect();
                Ok(self
                    .stations_by_line_group
                    .iter()
                    .filter(|s| s.line_group_cd.is_some_and(|g| common.contains(&g)))
                    .filter(|s| {
                        via_line_ids.is_empty() || via_line_ids.contains(&(s.line_cd as u32))
                    })
                    .cloned()
                    .collect())
            }
            async fn get_route_stops_by_station_cd(
                &self,
                _: u32,
                _: u32,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
        }

        /// Configurable mock line repository for testing
        struct ConfigurableMockLineRepository {
            lines_by_station_group: Vec<Line>,
        }

        impl ConfigurableMockLineRepository {
            fn new(lines_by_station_group: Vec<Line>) -> Self {
                Self {
                    lines_by_station_group,
                }
            }
        }

        #[async_trait::async_trait]
        impl LineRepository for ConfigurableMockLineRepository {
            async fn find_by_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn find_by_station_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn get_by_ids(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec_for_routes(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(self.lines_by_station_group.clone())
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                station_group_id_vec: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                self.get_by_station_group_id_vec(station_group_id_vec).await
            }
        }

        /// Configurable mock train type repository for testing
        struct ConfigurableMockTrainTypeRepository {
            train_types: Vec<TrainType>,
            group_lookup_count: std::sync::atomic::AtomicUsize,
            expected_line_group_id: Option<u32>,
        }

        impl ConfigurableMockTrainTypeRepository {
            fn new(train_types: Vec<TrainType>) -> Self {
                Self {
                    train_types,
                    expected_line_group_id: None,
                    group_lookup_count: Default::default(),
                }
            }

            fn with_expected_line_group_id(mut self, line_group_id: Option<u32>) -> Self {
                self.expected_line_group_id = line_group_id;
                self
            }
        }

        /// Check if a TrainType matches the given (line_group_id, line_id) pair.
        /// Matches on line_group_cd, and also checks line_id against tt.lines
        /// when populated.
        fn matches_pair(tt: &TrainType, line_group_id: u32, line_id: u32) -> bool {
            if tt.line_group_cd != Some(line_group_id as i32) {
                return false;
            }
            if tt.lines.is_empty() {
                return true;
            }
            tt.lines.iter().any(|l| l.line_cd == line_id as i32)
        }

        #[async_trait::async_trait]
        impl TrainTypeRepository for ConfigurableMockTrainTypeRepository {
            async fn find_by_line_group_id_and_line_id(
                &self,
                line_group_id: u32,
                line_id: u32,
            ) -> Result<Option<TrainType>, DomainError> {
                Ok(self
                    .train_types
                    .iter()
                    .find(|t| matches_pair(t, line_group_id, line_id))
                    .cloned())
            }
            async fn find_by_line_group_id_and_line_id_vec(
                &self,
                pairs: &[(u32, u32)],
            ) -> Result<std::collections::HashMap<(u32, u32), TrainType>, DomainError> {
                let mut map = std::collections::HashMap::new();
                for &(lg, lc) in pairs {
                    if let Some(tt) = self.train_types.iter().find(|t| matches_pair(t, lg, lc)) {
                        map.insert((lg, lc), tt.clone());
                    }
                }
                Ok(map)
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id_vec(
                &self,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_types_by_station_id_vec(
                &self,
                _: &[u32],
                line_group_id: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                if let Some(expected) = self.expected_line_group_id {
                    assert_eq!(
                        line_group_id,
                        Some(expected),
                        "get_types_by_station_id_vec called with unexpected line_group_id"
                    );
                }
                // Only return train types when line_group_id matches
                match line_group_id {
                    Some(_) => Ok(self.train_types.clone()),
                    None => Ok(vec![]),
                }
            }
            async fn get_by_line_group_id_vec(
                &self,
                line_group_ids: &[u32],
            ) -> Result<Vec<TrainType>, DomainError> {
                self.group_lookup_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(self
                    .train_types
                    .iter()
                    .filter(|t| {
                        t.line_group_cd
                            .is_some_and(|g| line_group_ids.contains(&(g as u32)))
                    })
                    .cloned()
                    .collect())
            }
        }

        /// Configurable mock company repository for testing
        struct ConfigurableMockCompanyRepository {
            companies: Vec<Company>,
        }

        impl ConfigurableMockCompanyRepository {
            fn new(companies: Vec<Company>) -> Self {
                Self { companies }
            }
        }

        #[async_trait::async_trait]
        impl CompanyRepository for ConfigurableMockCompanyRepository {
            async fn find_by_id_vec(&self, _: &[u32]) -> Result<Vec<Company>, DomainError> {
                Ok(self.companies.clone())
            }
        }

        /// Helper to create a test company
        fn create_test_company(company_cd: i32, name: &str) -> Company {
            Company::new(
                company_cd,
                1,
                name.to_string(),
                format!("{name}カナ"),
                format!("{name}ひらがな"),
                format!("{name} Romaji"),
                format!("{name} EN"),
                format!("{name} Full EN"),
                Some(format!("https://{}.example.com", name.to_lowercase())),
                1,
                0,
                1,
            )
        }

        /// Helper to create a test train type
        fn create_test_train_type_for_station(station_cd: i32, type_name: &str) -> TrainType {
            TrainType::new(
                Some(station_cd * 10), // id
                Some(station_cd),      // station_cd
                Some(1),               // type_cd
                Some(1000),            // line_group_cd
                Some(0),               // pass (not passing)
                type_name.to_string(),
                format!("{type_name}カナ"),
                Some(format!("{type_name} EN")),
                None,
                None,
                "#FF0000".to_string(),
                Some(0),
                Some(1),
            )
        }

        /// Helper to create a test line for station group
        fn create_test_line_for_station_group(line_cd: i32, station_g_cd: i32) -> Line {
            let mut line = create_test_line(line_cd);
            line.station_g_cd = Some(station_g_cd);
            line
        }

        /// Helper to create a bus stop station
        fn create_bus_stop(station_cd: i32, lat: f64, lon: f64, line_cd: i32) -> Station {
            let mut station = create_test_station(station_cd, station_cd, line_cd, None);
            station.lat = lat;
            station.lon = lon;
            station.transport_type = TransportType::Bus;
            station.line_name = Some("テストバス路線".to_string());
            station.line_type = Some(3); // bus type
            station
        }

        fn create_configurable_interactor(
            stations_by_group: Vec<Station>,
            bus_stops: Vec<Station>,
            lines: Vec<Line>,
            train_types: Vec<TrainType>,
            companies: Vec<Company>,
        ) -> QueryInteractor<
            ConfigurableMockStationRepository,
            ConfigurableMockLineRepository,
            ConfigurableMockTrainTypeRepository,
            ConfigurableMockCompanyRepository,
        > {
            create_configurable_interactor_with_line_group_id(
                stations_by_group,
                bus_stops,
                lines,
                train_types,
                companies,
                None,
            )
        }

        fn create_configurable_interactor_with_line_group_id(
            stations_by_group: Vec<Station>,
            bus_stops: Vec<Station>,
            lines: Vec<Line>,
            train_types: Vec<TrainType>,
            companies: Vec<Company>,
            expected_line_group_id: Option<u32>,
        ) -> QueryInteractor<
            ConfigurableMockStationRepository,
            ConfigurableMockLineRepository,
            ConfigurableMockTrainTypeRepository,
            ConfigurableMockCompanyRepository,
        > {
            QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: ConfigurableMockStationRepository::new(
                    stations_by_group,
                    bus_stops,
                ),
                line_repository: ConfigurableMockLineRepository::new(lines),
                train_type_repository: ConfigurableMockTrainTypeRepository::new(train_types)
                    .with_expected_line_group_id(expected_line_group_id),
                company_repository: ConfigurableMockCompanyRepository::new(companies),
            }
        }

        /// 到着時間推定へ渡す線路の長さの表は、系統の隣り合う駅の組に加えて、
        /// 環状線の継ぎ目の組 (末尾→先頭) も持つ。継ぎ目を跨ぐ弧を推定するため。
        #[tokio::test]
        async fn track_distances_cover_adjacent_pairs_and_the_seam() {
            let stations: Vec<Station> = (0..4)
                .map(|i| create_test_station(3000 + i, 30, 1, Some(3000)))
                .collect();
            let interactor = QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: ConfigurableMockStationRepository::new(vec![], vec![])
                    .with_track_distance(1234.0),
                line_repository: ConfigurableMockLineRepository::new(vec![]),
                train_type_repository: ConfigurableMockTrainTypeRepository::new(vec![]),
                company_repository: ConfigurableMockCompanyRepository::new(vec![]),
            };
            let refs: Vec<&Station> = stations.iter().collect();
            let track = interactor.track_distances_of(&refs).await.unwrap();
            let mut keys: Vec<(i32, i32)> = track.keys().copied().collect();
            keys.sort();
            assert_eq!(
                keys,
                vec![(3000, 3001), (3000, 3003), (3001, 3002), (3002, 3003)]
            );
            assert!(track.values().all(|d| *d == 1234.0));
        }

        #[tokio::test]
        async fn bus_route_includes_rail_transfers_for_the_matching_platform() {
            let mut stop = create_bus_stop(200, 35.0, 139.0, 20);
            stop.line_group_cd = Some(20);
            let mut other_platform = create_bus_stop(201, 35.001, 139.0, 20);
            other_platform.station_g_cd = stop.station_g_cd;
            other_platform.line_group_cd = stop.line_group_cd;
            let mut rail_station = create_test_station(300, 300, 30, None);
            rail_station.company_cd = Some(1);
            rail_station.line_symbol1 = Some("JY".to_string());
            rail_station.station_number1 = Some("01".to_string());
            let mut interactor = create_configurable_interactor(
                vec![],
                vec![],
                vec![],
                vec![],
                vec![create_test_company(1, "JR東日本")],
            );
            interactor.station_repository.stations_by_line_group =
                vec![stop.clone(), other_platform];
            interactor
                .station_repository
                .nearby_rail_stations
                .insert(stop.station_cd, vec![rail_station]);

            let stations = interactor
                .get_stations_by_line_group_id(20, TransportTypeFilter::RailAndBus)
                .await
                .unwrap();
            let line = &stations[0].lines[0];
            assert_eq!(line.line_cd, 30);
            assert_eq!(line.company.as_ref().unwrap().company_cd, 1);
            let destination = line.station.as_ref().unwrap();
            assert_eq!(destination.station_cd, 300);
            assert_eq!(destination.station_numbers[0].station_number, "JY-01");
            assert!(stations[1].lines.is_empty());

            let bus_only = interactor
                .get_stations_by_line_group_id(20, TransportTypeFilter::Bus)
                .await
                .unwrap();
            assert_eq!(bus_only.len(), 2);
            assert!(bus_only.iter().all(|station| station.lines.is_empty()));

            interactor.station_fields = Fields::EMPTY;
            interactor.station_fields.include("lines").include("id");
            let ids_only = interactor
                .get_stations_by_line_group_id(20, TransportTypeFilter::RailAndBus)
                .await
                .unwrap();
            let [transfer] = ids_only[0].lines.as_slice() else {
                panic!("expected one rail transfer");
            };
            assert_eq!(transfer.line_cd, 30);
            assert!(transfer.station.is_none());
            assert!(ids_only[1].lines.is_empty());
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_enriches_company_info() {
            // Create test data
            let company1 = create_test_company(1, "JR東日本");
            let company2 = create_test_company(2, "東京メトロ");

            let mut station1 = create_test_station(101, 1001, 100, Some(1000));
            station1.company_cd = Some(1);

            let mut station2 = create_test_station(102, 1002, 200, Some(2000));
            station2.company_cd = Some(2);

            let line1 = create_test_line_for_station_group(100, 1001);
            let line2 = create_test_line_for_station_group(200, 1002);

            let interactor = create_configurable_interactor(
                vec![station1.clone(), station2.clone()],
                vec![],
                vec![line1, line2],
                vec![],
                vec![company1.clone(), company2.clone()],
            );

            let stations = vec![station1, station2];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 2);

            // Check that station1's line has the correct company
            let station1_result = &result[0];
            assert!(station1_result.line.is_some());
            let line1_result = station1_result.line.as_ref().unwrap();
            assert!(line1_result.company.is_some());
            assert_eq!(line1_result.company.as_ref().unwrap().company_cd, 1);
            assert_eq!(
                line1_result.company.as_ref().unwrap().company_name,
                "JR東日本"
            );

            // Check that station2's line has the correct company
            let station2_result = &result[1];
            assert!(station2_result.line.is_some());
            let line2_result = station2_result.line.as_ref().unwrap();
            assert!(line2_result.company.is_some());
            assert_eq!(line2_result.company.as_ref().unwrap().company_cd, 2);
            assert_eq!(
                line2_result.company.as_ref().unwrap().company_name,
                "東京メトロ"
            );
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_enriches_train_type_info() {
            let company = create_test_company(1, "JR東日本");
            let train_type = create_test_train_type_for_station(101, "快速");

            let mut station = create_test_station(101, 1001, 100, Some(1000));
            station.company_cd = Some(1);

            let line = create_test_line_for_station_group(100, 1001);

            let interactor = create_configurable_interactor_with_line_group_id(
                vec![station.clone()],
                vec![],
                vec![line],
                vec![train_type.clone()],
                vec![company],
                Some(1000),
            );

            let stations = vec![station];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    Some(1000),
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);

            let station_result = &result[0];
            assert!(station_result.train_type.is_some());
            let train_type_result = station_result.train_type.as_ref().unwrap();
            assert_eq!(train_type_result.type_name, "快速");
            assert_eq!(train_type_result.station_cd, Some(101));
        }

        // 系統1035の品川は同一station_cdで急行→特急の2行を持つ。
        // 並びを逆転して羽田空港方面へ走っても両側の種別を失わないこと。
        #[tokio::test]
        async fn junction_train_types_preserve_each_occurrence() {
            for multiple_groups in [false, true] {
                for reverse in [false, true] {
                    let mut express = create_test_train_type_for_station(2700102, "急行");
                    express.id = Some(1);
                    express.type_cd = Some(310);
                    express.line_group_cd = Some(1035);
                    let mut limited = express.clone();
                    limited.id = Some(2);
                    limited.type_cd = Some(306);
                    limited.type_name = "特急".to_string();
                    let mut other_group = express.clone();
                    other_group.id = Some(3);
                    other_group.line_group_cd = Some(2000);
                    let mut types = vec![express, limited];
                    if multiple_groups {
                        types.push(other_group);
                    }
                    let mut stations: Vec<Station> = types
                        .iter()
                        .map(|tt| {
                            let mut station =
                                create_test_station(2700102, 1130103, 27001, tt.line_group_cd);
                            station.station_name = "品川".to_string();
                            station.sst_id = tt.id;
                            station.type_cd = tt.type_cd;
                            station
                        })
                        .collect();
                    if reverse {
                        stations.reverse();
                    }
                    let expected: Vec<_> = stations.iter().map(|s| s.sst_id).collect();
                    let interactor = QueryInteractor {
                        fields: Default::default(),
                        station_fields: Default::default(),
                        station_repository: ConfigurableMockStationRepository::new(
                            stations.clone(),
                            vec![],
                        )
                        .with_line_group_stations(stations.clone()),
                        line_repository: ConfigurableMockLineRepository::new(vec![
                            create_test_line_for_station_group(27001, 1130103),
                        ]),
                        train_type_repository: ConfigurableMockTrainTypeRepository::new(types),
                        company_repository: ConfigurableMockCompanyRepository::new(vec![]),
                    };
                    let result = if multiple_groups {
                        interactor
                            .get_stations_by_line_group_id_vec(
                                &[1035, 2000],
                                TransportTypeFilter::Rail,
                            )
                            .await
                            .unwrap()
                    } else {
                        interactor
                            .update_station_vec_with_attributes(
                                stations,
                                Some(1035),
                                TransportTypeFilter::Rail,
                                false,
                            )
                            .await
                            .unwrap()
                    };
                    assert_eq!(result.len(), expected.len());
                    for (station, id) in result.iter().zip(expected) {
                        assert_eq!(station.train_type.as_ref().unwrap().id, id);
                        assert_eq!(
                            station.train_type.as_ref().unwrap().type_cd,
                            station.type_cd
                        );
                        let nested = station.line.as_ref().unwrap().station.as_ref().unwrap();
                        assert_eq!(nested.train_type.as_ref().unwrap().id, id);
                        assert_eq!(nested.sst_id, station.sst_id);
                        assert_eq!(nested.type_cd, station.type_cd);
                        assert_eq!(nested.line_group_cd, station.line_group_cd);
                        let nested = station.lines[0].station.as_ref().unwrap();
                        assert_eq!(nested.train_type.as_ref().unwrap().id, id);
                        assert_eq!(nested.sst_id, station.sst_id);
                        assert_eq!(nested.type_cd, station.type_cd);
                        assert_eq!(nested.line_group_cd, station.line_group_cd);
                    }
                }
            }
        }

        /// 同一系統・グループでも、自路線のネスト駅は元のポールを参照する。
        #[tokio::test]
        async fn own_line_nested_station_keeps_each_bus_platform() {
            let mut first = create_test_station(101, 1001, 100, None);
            first.transport_type = TransportType::Bus;
            first.platform_code = Some("1".into());
            let mut second = first.clone();
            second.station_cd = 102;
            second.platform_code = Some("2".into());
            let stations = vec![first, second];
            let mut line = create_test_line_for_station_group(100, 1001);
            line.transport_type = TransportType::Bus;
            let mut interactor = QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: ConfigurableMockStationRepository::new(
                    stations.clone(),
                    vec![],
                ),
                line_repository: ConfigurableMockLineRepository::new(vec![line]),
                train_type_repository: ConfigurableMockTrainTypeRepository::new(vec![]),
                company_repository: ConfigurableMockCompanyRepository::new(vec![]),
            };
            let mut transfers_only = Fields::EMPTY;
            transfers_only
                .include("lines")
                .include("station")
                .include("platformCode");
            for fields in [Fields::All, transfers_only] {
                let needs_own_station = fields.child("line").has("station");
                interactor.station_fields = fields;
                let result = interactor
                    .update_station_vec_with_attributes(
                        stations.clone(),
                        None,
                        TransportTypeFilter::Bus,
                        false,
                    )
                    .await
                    .unwrap();

                assert_eq!(result.len(), 2);
                for (station, code) in result.iter().zip(["1", "2"]) {
                    assert_eq!(
                        station.line.as_ref().unwrap().station.is_some(),
                        needs_own_station
                    );
                    let nested = station.lines[0].station.as_ref().unwrap();
                    assert_eq!(nested.station_cd, station.station_cd);
                    assert_eq!(nested.platform_code.as_deref(), Some(code));
                }
            }
        }

        #[tokio::test]
        async fn other_line_nested_station_uses_its_sst_row() {
            for (sst_id, expected_id) in [(Some(1), Some(1)), (Some(99), None), (None, Some(2))] {
                let parent = create_test_station(101, 1001, 100, Some(1000));
                let mut other = create_test_station(201, 1001, 200, Some(1000));
                other.sst_id = sst_id;
                let mut first = create_test_train_type_for_station(201, "急行");
                first.id = Some(1);
                let mut last = first.clone();
                last.id = Some(2);
                last.type_name = "特急".to_string();
                let interactor = QueryInteractor {
                    fields: Default::default(),
                    station_fields: Default::default(),
                    station_repository: ConfigurableMockStationRepository::new(
                        vec![parent.clone(), other],
                        vec![],
                    ),
                    line_repository: ConfigurableMockLineRepository::new(vec![
                        create_test_line_for_station_group(100, 1001),
                        create_test_line_for_station_group(200, 1001),
                    ]),
                    train_type_repository: ConfigurableMockTrainTypeRepository::new(vec![
                        first, last,
                    ]),
                    company_repository: ConfigurableMockCompanyRepository::new(vec![]),
                };
                let result = interactor
                    .update_station_vec_with_attributes(
                        vec![parent],
                        Some(1000),
                        TransportTypeFilter::Rail,
                        false,
                    )
                    .await
                    .unwrap();
                let nested = result[0]
                    .lines
                    .iter()
                    .find(|line| line.line_cd == 200)
                    .unwrap()
                    .station
                    .as_ref()
                    .unwrap();
                assert_eq!(nested.sst_id, sst_id);
                assert_eq!(nested.train_type.as_ref().and_then(|tt| tt.id), expected_id);
            }
        }

        #[test]
        fn train_type_lookup_does_not_replace_a_missing_row_with_another_occurrence() {
            let tt = create_test_train_type_for_station(101, "急行");
            let types = vec![tt];
            let lookup = StationTrainTypes::new(&types);
            let mut station = create_test_station(101, 1001, 100, Some(1000));
            // 行IDのない従来の駅データでは駅IDによる補完を維持する。
            assert!(lookup.get(&station).is_some());
            station.sst_id = Some(-1);
            assert!(lookup.get(&station).is_none());
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_adds_line_symbols() {
            let company = create_test_company(1, "JR東日本");

            let mut station = create_test_station(101, 1001, 100, Some(1000));
            station.company_cd = Some(1);

            let line = create_test_line_for_station_group(100, 1001);

            let interactor = create_configurable_interactor(
                vec![station.clone()],
                vec![],
                vec![line],
                vec![],
                vec![company],
            );

            let stations = vec![station];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);

            let station_result = &result[0];
            assert!(station_result.line.is_some());
            let line_result = station_result.line.as_ref().unwrap();

            // Line symbols should be populated via get_line_symbols
            assert!(!line_result.line_symbols.is_empty());
            assert_eq!(line_result.line_symbols[0].symbol, "T");
            assert_eq!(line_result.line_symbols[0].color, "FF0000");
            assert_eq!(line_result.line_symbols[0].shape, "round");
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_adds_nearby_bus_routes_for_rail() {
            let company = create_test_company(1, "JR東日本");
            let bus_company = create_test_company(100, "都営バス");

            // Rail station at Tokyo Station coordinates
            let mut rail_station = create_test_station(101, 1001, 100, Some(1000));
            rail_station.company_cd = Some(1);
            rail_station.lat = 35.6812;
            rail_station.lon = 139.7671;
            rail_station.transport_type = TransportType::Rail;

            // Bus stop within 300m radius (approximately 200m north)
            let bus_stop = create_bus_stop(
                201, 35.6830, // ~200m north of rail station
                139.7671, 500,
            );

            let rail_line = create_test_line_for_station_group(100, 1001);

            // Create a bus line that matches the bus stop's station_g_cd
            let mut bus_line = create_test_line(500);
            bus_line.station_g_cd = Some(201); // Matches bus_stop.station_g_cd
            bus_line.transport_type = TransportType::Bus;
            bus_line.line_name = "テストバス路線".to_string();

            let interactor = create_configurable_interactor(
                vec![rail_station.clone()],
                vec![bus_stop],
                vec![rail_line, bus_line], // Include both rail and bus lines
                vec![],
                vec![company, bus_company],
            );

            let stations = vec![rail_station];
            // Bus routes are added only when transport_type is RailAndBus
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::RailAndBus,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);

            let station_result = &result[0];
            // Should have the rail line plus nearby bus routes in lines array
            assert!(!station_result.lines.is_empty());

            // Check that bus line was added (line_cd 500 from the bus stop)
            let has_bus_line = station_result
                .lines
                .iter()
                .any(|l| l.transport_type == TransportType::Bus);
            assert!(
                has_bus_line,
                "Rail station should have nearby bus routes added when transport_type is RailAndBus"
            );
        }

        #[tokio::test]
        async fn nearby_bus_routes_keep_stations_beyond_fifty_candidates() {
            for (skip_types_join, prefetched) in [(false, false), (true, false), (true, true)] {
                let rail = create_test_station(101, 1001, 100, None);
                let mut stops = Vec::new();
                let mut lines = vec![create_test_line_for_station_group(100, 1001)];
                for i in 0..60 {
                    let mut stop = create_bus_stop(200 + i, rail.lat, rail.lon, 500 + i);
                    stop.station_g_cd = 200;
                    stop.platform_code = Some("7".to_string());
                    let mut line = create_test_line_for_station_group(500 + i, 200);
                    line.transport_type = TransportType::Bus;
                    stops.push(stop);
                    lines.push(line);
                }
                // 同じグループの路線は、対応する停留所が距離外でも従来どおり一覧に残します。
                let mut outside_line = create_test_line_for_station_group(999, 200);
                outside_line.transport_type = TransportType::Bus;
                lines.push(outside_line);
                // 候補順の先頭を選ぶ既存動作を維持し、ここでは距離順を再計算しません。
                stops[0].lat += 0.001;
                let mut later_stop = stops[0].clone();
                later_stop.station_cd = 9999;
                later_stop.lat = rail.lat;
                stops.push(later_stop);
                let mut outside_stop = create_bus_stop(9998, rail.lat + 0.01, rail.lon, 999);
                outside_stop.station_g_cd = 200;
                stops.push(outside_stop);
                let interactor = create_configurable_interactor(
                    vec![rail.clone()],
                    stops,
                    lines,
                    vec![],
                    vec![],
                );
                let prefetched_stations = prefetched.then(|| vec![rail.clone()]);
                let result = interactor
                    .update_station_vec_with_attributes_inner(
                        vec![rail],
                        None,
                        TransportTypeFilter::RailAndBus,
                        skip_types_join,
                        prefetched_stations,
                    )
                    .await
                    .unwrap();
                let buses: Vec<_> = result[0]
                    .lines
                    .iter()
                    .filter(|line| line.transport_type == TransportType::Bus)
                    .collect();
                assert_eq!(buses.len(), 61);
                assert_eq!(buses[60].line_cd, 999);
                assert!(buses[60].station.is_none());
                for (i, line) in buses.iter().take(60).enumerate() {
                    assert_eq!(line.line_cd, 500 + i as i32);
                    let stop = line
                        .station
                        .as_ref()
                        .expect("every bus route must be selectable");
                    assert_eq!(stop.line_cd, line.line_cd);
                    assert_eq!(stop.station_cd, 200 + i as i32);
                    assert_eq!(stop.platform_code.as_deref(), Some("7"));
                }
            }
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_no_bus_routes_when_transport_type_is_rail()
        {
            let company = create_test_company(1, "JR東日本");

            // Rail station
            let mut rail_station = create_test_station(101, 1001, 100, Some(1000));
            rail_station.company_cd = Some(1);
            rail_station.lat = 35.6812;
            rail_station.lon = 139.7671;
            rail_station.transport_type = TransportType::Rail;

            // Bus stop nearby
            let bus_stop = create_bus_stop(201, 35.6830, 139.7671, 500);

            let rail_line = create_test_line_for_station_group(100, 1001);

            let mut bus_line = create_test_line(500);
            bus_line.station_g_cd = Some(201);
            bus_line.transport_type = TransportType::Bus;

            let interactor = create_configurable_interactor(
                vec![rail_station.clone()],
                vec![bus_stop],
                vec![rail_line, bus_line],
                vec![],
                vec![company],
            );

            // When transport_type is Rail, bus routes should NOT be added
            let stations = vec![rail_station];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);

            let station_result = &result[0];
            // Should NOT have bus lines when transport_type is Rail
            let has_bus_line = station_result
                .lines
                .iter()
                .any(|l| l.transport_type == TransportType::Bus);
            assert!(
                !has_bus_line,
                "Should not add bus routes when transport_type is Rail"
            );
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_missing_company_key_no_panic() {
            // Station references company_cd that doesn't exist in the map
            let mut station = create_test_station(101, 1001, 100, Some(1000));
            station.company_cd = Some(999); // Company ID that doesn't exist

            let line = create_test_line_for_station_group(100, 1001);

            // Empty companies list - company_cd 999 won't be found
            let interactor = create_configurable_interactor(
                vec![station.clone()],
                vec![],
                vec![line],
                vec![],
                vec![], // No companies
            );

            let stations = vec![station];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed even with missing company");

            assert_eq!(result.len(), 1);

            // Company should be None (default) when not found in map
            let station_result = &result[0];
            assert!(station_result.line.is_some());
            let line_result = station_result.line.as_ref().unwrap();
            assert!(
                line_result.company.is_none(),
                "Company should be None when not found in map"
            );
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_missing_train_type_key_no_panic() {
            let company = create_test_company(1, "JR東日本");

            let mut station = create_test_station(101, 1001, 100, Some(1000));
            station.company_cd = Some(1);

            let line = create_test_line_for_station_group(100, 1001);

            // Train type for a different station_cd
            let train_type = create_test_train_type_for_station(999, "快速"); // Different station_cd

            let interactor = create_configurable_interactor(
                vec![station.clone()],
                vec![],
                vec![line],
                vec![train_type],
                vec![company],
            );

            let stations = vec![station];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed even with missing train type");

            assert_eq!(result.len(), 1);

            // Train type should be None (default) when station_cd doesn't match
            let station_result = &result[0];
            assert!(
                station_result.train_type.is_none(),
                "Train type should be None when station_cd doesn't match"
            );
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_no_train_type_when_line_group_id_none() {
            let company = create_test_company(1, "JR東日本");
            let train_type = create_test_train_type_for_station(101, "快速");

            let mut station = create_test_station(101, 1001, 100, Some(1000));
            station.company_cd = Some(1);

            let line = create_test_line_for_station_group(100, 1001);

            // Even though train_types are provided, line_group_id=None should skip the query
            let interactor = create_configurable_interactor(
                vec![station.clone()],
                vec![],
                vec![line],
                vec![train_type],
                vec![company],
            );

            let stations = vec![station];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);
            assert!(
                result[0].train_type.is_none(),
                "Train type should be None when line_group_id is None"
            );
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_empty_input() {
            let interactor = create_configurable_interactor(vec![], vec![], vec![], vec![], vec![]);

            let stations: Vec<Station> = vec![];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed with empty input");

            assert!(result.is_empty());
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_multiple_stations_same_line() {
            let company = create_test_company(1, "JR東日本");
            let train_type1 = create_test_train_type_for_station(101, "快速");
            let train_type2 = create_test_train_type_for_station(102, "各停");

            let mut station1 = create_test_station(101, 1001, 100, Some(1000));
            station1.company_cd = Some(1);

            let mut station2 = create_test_station(102, 1001, 100, Some(1000)); // Same station_g_cd
            station2.company_cd = Some(1);

            let line = create_test_line_for_station_group(100, 1001);

            let interactor = create_configurable_interactor_with_line_group_id(
                vec![station1.clone(), station2.clone()],
                vec![],
                vec![line],
                vec![train_type1, train_type2],
                vec![company.clone()],
                Some(1000),
            );

            let stations = vec![station1, station2];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    Some(1000),
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 2);

            // Both stations should have the same company
            for station_result in &result {
                assert!(station_result.line.is_some());
                let line_result = station_result.line.as_ref().unwrap();
                assert!(line_result.company.is_some());
                assert_eq!(line_result.company.as_ref().unwrap().company_cd, 1);
            }

            // Each station should have its own train type
            assert!(result[0].train_type.is_some());
            assert_eq!(result[0].train_type.as_ref().unwrap().type_name, "快速");
            assert!(result[1].train_type.is_some());
            assert_eq!(result[1].train_type.as_ref().unwrap().type_name, "各停");
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_station_numbers_populated() {
            let company = create_test_company(1, "JR東日本");

            let mut station = create_test_station(101, 1001, 100, Some(1000));
            station.company_cd = Some(1);
            station.station_number1 = Some("01".to_string());
            station.station_number2 = Some("02".to_string());
            station.line_symbol1 = Some("JY".to_string());
            station.line_symbol2 = Some("JK".to_string());
            station.line_symbol1_color = Some("00B261".to_string());
            station.line_symbol2_color = Some("0078BA".to_string());
            station.line_symbol1_shape = Some("round".to_string());
            station.line_symbol2_shape = Some("round".to_string());

            let line = create_test_line_for_station_group(100, 1001);

            let interactor = create_configurable_interactor(
                vec![station.clone()],
                vec![],
                vec![line],
                vec![],
                vec![company],
            );

            let stations = vec![station];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);

            let station_result = &result[0];
            assert_eq!(station_result.station_numbers.len(), 2);
            assert_eq!(station_result.station_numbers[0].station_number, "JY-01");
            assert_eq!(station_result.station_numbers[0].line_symbol, "JY");
            assert_eq!(station_result.station_numbers[1].station_number, "JK-02");
            assert_eq!(station_result.station_numbers[1].line_symbol, "JK");
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_lines_array_populated() {
            let company = create_test_company(1, "JR東日本");

            let mut station = create_test_station(101, 1001, 100, Some(1000));
            station.company_cd = Some(1);

            // Multiple lines associated with the same station group
            let mut line1 = create_test_line_for_station_group(100, 1001);
            line1.line_name = "山手線".to_string();
            let mut line2 = create_test_line_for_station_group(200, 1001);
            line2.line_name = "京浜東北線".to_string();

            let interactor = create_configurable_interactor(
                vec![station.clone()],
                vec![],
                vec![line1, line2],
                vec![],
                vec![company],
            );

            let stations = vec![station];
            let result = interactor
                .update_station_vec_with_attributes(
                    stations,
                    None,
                    TransportTypeFilter::Rail,
                    false,
                )
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);

            let station_result = &result[0];
            // Should have both lines in the lines array
            assert_eq!(station_result.lines.len(), 2);

            let line_names: Vec<&str> = station_result
                .lines
                .iter()
                .map(|l| l.line_name.as_str())
                .collect();
            assert!(line_names.contains(&"山手線"));
            assert!(line_names.contains(&"京浜東北線"));

            // Each line in the array should have company and line_symbols populated
            for line in &station_result.lines {
                assert!(line.company.is_some());
                assert!(!line.line_symbols.is_empty());
            }
        }

        #[tokio::test]
        async fn test_update_station_vec_with_attributes_skip_types_join_enriches_correctly() {
            let company = create_test_company(1, "JR東日本");

            // stations_by_group にはtype系フィールドを持つstationを設定する。
            // skip_types_join=true の場合、get_by_station_group_id_vec_no_types が呼ばれ
            // type系フィールドが除去された状態で返される。
            let mut station_with_types = create_test_station(101, 1001, 100, Some(5000));
            station_with_types.company_cd = Some(1);
            station_with_types.has_train_types = true;
            station_with_types.type_name = Some("快速".to_string());
            station_with_types.type_name_k = Some("カイソク".to_string());
            station_with_types.type_name_r = Some("Rapid".to_string());
            station_with_types.type_cd = Some(1);
            station_with_types.type_id = Some(1);
            station_with_types.pass = Some(0);
            station_with_types.color = Some("FF0000".to_string());
            station_with_types.direction = Some(0);
            station_with_types.kind = Some(0);

            // 入力stationはtype系フィールドあり（enrichment対象）
            let mut station = create_test_station(101, 1001, 100, Some(5000));
            station.company_cd = Some(1);

            let mut line = create_test_line(100);
            line.station_g_cd = Some(1001);

            let interactor = create_configurable_interactor(
                vec![station_with_types],
                vec![],
                vec![line],
                vec![],
                vec![company],
            );

            let stations = vec![station];
            let result = interactor
                .update_station_vec_with_attributes(stations, None, TransportTypeFilter::Rail, true)
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);
            let station_result = &result[0];

            // lines, company, station_numbers should still be enriched
            assert!(!station_result.lines.is_empty());
            assert!(station_result.line.is_some());
            assert!(!station_result.station_numbers.is_empty());

            // train_type should be None since line_group_id is None for train_type_map lookup
            assert!(station_result.train_type.is_none());

            // Lines should have company populated
            for line in &station_result.lines {
                assert!(line.company.is_some());
                assert!(!line.line_symbols.is_empty());
            }

            // skip_types_join=true なので lines[*].station のtype系フィールドは
            // get_by_station_group_id_vec_no_types により除去されているべき
            for line in &station_result.lines {
                if let Some(ref nested_station) = line.station {
                    assert!(
                        nested_station.line_group_cd.is_none(),
                        "nested station line_group_cd should be None with skip_types_join"
                    );
                    assert!(
                        nested_station.type_name.is_none(),
                        "nested station type_name should be None with skip_types_join"
                    );
                    assert!(
                        nested_station.pass.is_none(),
                        "nested station pass should be None with skip_types_join"
                    );
                    assert!(
                        !nested_station.has_train_types,
                        "nested station has_train_types should be false with skip_types_join"
                    );
                }
            }

            // station.line.station は入力stationのcloneなので、元の値を保持する
            // （station_lookupからではなく直接cloneされるため）
            let line_station = station_result
                .line
                .as_ref()
                .unwrap()
                .station
                .as_ref()
                .unwrap();
            assert_eq!(
                line_station.station_cd, 101,
                "line.station should reference the correct station"
            );
        }

        #[tokio::test]
        async fn test_get_stations_by_line_group_id_vec_populates_train_type() {
            let company = create_test_company(1, "JR東日本");

            let mut station1 = create_test_station(101, 1001, 100, Some(1000));
            station1.company_cd = Some(1);

            let mut station2 = create_test_station(201, 2001, 200, Some(2000));
            station2.company_cd = Some(1);

            let train_type1 = create_test_train_type_for_station(101, "快速");
            let mut train_type2 = create_test_train_type_for_station(201, "特急");
            train_type2.line_group_cd = Some(2000);

            let line1 = create_test_line_for_station_group(100, 1001);
            let line2 = create_test_line_for_station_group(200, 2001);

            let station_repo = ConfigurableMockStationRepository::new(
                vec![station1.clone(), station2.clone()],
                vec![],
            )
            .with_line_group_stations(vec![station1.clone(), station2.clone()]);

            let interactor = QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: station_repo,
                line_repository: ConfigurableMockLineRepository::new(vec![line1, line2]),
                train_type_repository: ConfigurableMockTrainTypeRepository::new(vec![
                    train_type1.clone(),
                    train_type2.clone(),
                ]),
                company_repository: ConfigurableMockCompanyRepository::new(vec![company]),
            };

            let result = interactor
                .get_stations_by_line_group_id_vec(&[1000, 2000], TransportTypeFilter::Rail)
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 2);

            // top-level train_type が設定されていること
            let s1 = result.iter().find(|s| s.station_cd == 101).unwrap();
            assert!(
                s1.train_type.is_some(),
                "station 101 should have train_type"
            );
            assert_eq!(s1.train_type.as_ref().unwrap().type_name, "快速");
            assert_eq!(s1.train_type.as_ref().unwrap().station_cd, Some(101));
            // station.line.station.train_type も設定されていること
            let line_station1 = s1.line.as_ref().unwrap().station.as_ref().unwrap();
            assert!(
                line_station1.train_type.is_some(),
                "station 101 line.station should have train_type"
            );
            assert_eq!(line_station1.train_type.as_ref().unwrap().type_name, "快速");

            let s2 = result.iter().find(|s| s.station_cd == 201).unwrap();
            assert!(
                s2.train_type.is_some(),
                "station 201 should have train_type"
            );
            assert_eq!(s2.train_type.as_ref().unwrap().type_name, "特急");
            assert_eq!(s2.train_type.as_ref().unwrap().station_cd, Some(201));
            // station.line.station.train_type も設定されていること
            let line_station2 = s2.line.as_ref().unwrap().station.as_ref().unwrap();
            assert!(
                line_station2.train_type.is_some(),
                "station 201 line.station should have train_type"
            );
            assert_eq!(line_station2.train_type.as_ref().unwrap().type_name, "特急");
        }

        #[tokio::test]
        async fn test_get_stations_by_line_group_id_vec_populates_nested_train_type() {
            let company = create_test_company(1, "JR東日本");

            let mut station = create_test_station(101, 1001, 100, Some(1000));
            station.company_cd = Some(1);

            // 同じstation_g_cdで別路線のstation（lines配列内のネスト先になる）
            let mut station_other_line = create_test_station(102, 1001, 200, Some(1000));
            station_other_line.company_cd = Some(1);

            let train_type1 = create_test_train_type_for_station(101, "快速");
            let train_type2 = create_test_train_type_for_station(102, "快速");

            let line1 = create_test_line_for_station_group(100, 1001);
            let line2 = create_test_line_for_station_group(200, 1001);

            let station_repo = ConfigurableMockStationRepository::new(
                vec![station.clone(), station_other_line.clone()],
                vec![],
            )
            .with_line_group_stations(vec![station.clone()]);

            let interactor = QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: station_repo,
                line_repository: ConfigurableMockLineRepository::new(vec![line1, line2]),
                train_type_repository: ConfigurableMockTrainTypeRepository::new(vec![
                    train_type1.clone(),
                    train_type2.clone(),
                ]),
                company_repository: ConfigurableMockCompanyRepository::new(vec![company]),
            };

            let result = interactor
                .get_stations_by_line_group_id_vec(&[1000], TransportTypeFilter::Rail)
                .await
                .expect("Should succeed");

            assert_eq!(result.len(), 1);

            let station_result = &result[0];
            // top-level train_type
            assert!(
                station_result.train_type.is_some(),
                "top-level station should have train_type"
            );
            assert_eq!(
                station_result.train_type.as_ref().unwrap().type_name,
                "快速"
            );

            // station.line.station.train_type も設定されていること
            let line_station = station_result
                .line
                .as_ref()
                .unwrap()
                .station
                .as_ref()
                .unwrap();
            assert!(
                line_station.train_type.is_some(),
                "line.station should have train_type"
            );
            assert_eq!(line_station.train_type.as_ref().unwrap().type_name, "快速");

            // nested stations in lines[] should also have train_type
            for line in &station_result.lines {
                if let Some(ref nested_station) = line.station {
                    assert!(
                        nested_station.train_type.is_some(),
                        "nested station (station_cd={}) should have train_type",
                        nested_station.station_cd
                    );
                    assert_eq!(
                        nested_station.train_type.as_ref().unwrap().type_name,
                        "快速"
                    );
                }
            }
        }

        #[tokio::test]
        async fn line_group_list_fetches_types_only_for_selected_train_type_paths() {
            for (path, expected_calls) in [
                (&["lines", "id"][..], 0),
                (&["line", "station", "id"][..], 0),
                (&["lines", "station", "id"][..], 0),
                (&["trainType", "name"][..], 1),
                (&["line", "station", "trainType", "name"][..], 1),
                (&["lines", "station", "trainType", "name"][..], 1),
            ] {
                let station = create_test_station(101, 1001, 100, Some(1000));
                let mut interactor = create_configurable_interactor(
                    vec![station.clone()],
                    vec![],
                    vec![create_test_line_for_station_group(100, 1001)],
                    vec![create_test_train_type_for_station(101, "快速")],
                    vec![],
                );
                interactor.station_repository = interactor
                    .station_repository
                    .with_line_group_stations(vec![station]);
                interactor.station_fields = Fields::EMPTY;
                let mut fields = &mut interactor.station_fields;
                for field in path {
                    fields = fields.include(field);
                }
                let result = interactor
                    .get_stations_by_line_group_id_vec(&[1000], TransportTypeFilter::Rail)
                    .await
                    .unwrap();
                assert_eq!(result.len(), 1);
                assert_eq!(
                    interactor
                        .train_type_repository
                        .group_lookup_count
                        .load(std::sync::atomic::Ordering::Relaxed),
                    expected_calls,
                    "{path:?}"
                );
            }
        }

        #[tokio::test]
        async fn test_get_stations_by_line_group_id_vec_empty_input() {
            let interactor = create_configurable_interactor(vec![], vec![], vec![], vec![], vec![]);

            let result = interactor
                .get_stations_by_line_group_id_vec(&[], TransportTypeFilter::Rail)
                .await
                .expect("Should succeed");

            assert!(result.is_empty());
        }

        /// 駅グループ `station_group_id` を東西に 1km 間隔で並べた停車駅。
        fn create_connected_stop(
            station_cd: i32,
            station_group_id: i32,
            line_group_id: i32,
            pass: i32,
        ) -> Station {
            let mut station = create_test_station(
                station_cd,
                station_group_id,
                line_group_id,
                Some(line_group_id),
            );
            station.lon = 139.7 + f64::from(station_group_id) * 0.011;
            station.type_id = Some(line_group_id);
            station.sst_id = Some(station_cd);
            station.type_cd = Some(line_group_id);
            station.type_name = Some(format!("種別{line_group_id}"));
            station.type_name_k = Some(format!("シュベツ{line_group_id}"));
            station.pass = Some(pass);
            station.stop_condition = if pass == 1 {
                StopCondition::Not
            } else {
                StopCondition::All
            };
            station
        }

        /// 駅グループは西から 1, 5, 2, 3, 4 の順に並ぶ (5 は 1 と 2 の間)。
        /// 1 -> 4 は 100 -> 200 -> 300 の乗り継ぎと、北へ 50km 以上大回りする
        /// 直通の系統 500 (途中 6) で行ける。
        fn create_connected_route_interactor() -> QueryInteractor<
            ConfigurableMockStationRepository,
            ConfigurableMockLineRepository,
            ConfigurableMockTrainTypeRepository,
            ConfigurableMockCompanyRepository,
        > {
            let mut stops = vec![
                create_connected_stop(101, 1, 100, 0),
                create_connected_stop(105, 5, 100, 1),
                create_connected_stop(102, 2, 100, 0),
                create_connected_stop(202, 2, 200, 0),
                create_connected_stop(203, 3, 200, 0),
                create_connected_stop(303, 3, 300, 0),
                create_connected_stop(304, 4, 300, 0),
                create_connected_stop(501, 1, 500, 0),
                create_connected_stop(506, 6, 500, 0),
                create_connected_stop(504, 4, 500, 0),
                // 100 と同じ路線を走り、5 にも止まる並行種別 (各停)。探索は
                // 停車駅の少ない 100 を選ぶが、区間の種別一覧には出る
                create_connected_stop(601, 1, 600, 0),
                create_connected_stop(605, 5, 600, 0),
                create_connected_stop(602, 2, 600, 0),
            ];
            // 5 は座標の上で 1 と 2 の間、6 は 2 と 3 の中間の遠く北に置く
            stops[1].lon = 139.7 + 1.5 * 0.011;
            stops[8].lon = 139.7 + 2.5 * 0.011;
            stops[8].lat += 0.5;
            stops[11].lon = stops[1].lon;
            for stop in &mut stops[10..13] {
                stop.line_cd = 100;
            }
            // 系統ごとに先頭の駅を指す列車種別を 1 つずつ
            let train_types = [(100, 101), (200, 202), (300, 303), (500, 501), (600, 601)]
                .into_iter()
                .map(|(line_group_id, station_cd)| {
                    TrainType::new(
                        Some(line_group_id),
                        Some(station_cd),
                        Some(line_group_id),
                        Some(line_group_id),
                        Some(0),
                        format!("種別{line_group_id}"),
                        format!("シュベツ{line_group_id}"),
                        None,
                        None,
                        None,
                        "#000000".to_string(),
                        Some(0),
                        Some(0),
                    )
                })
                .collect();

            QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: ConfigurableMockStationRepository::new(vec![], vec![])
                    .with_line_group_stations(stops),
                line_repository: ConfigurableMockLineRepository::new(vec![]),
                train_type_repository: ConfigurableMockTrainTypeRepository::new(train_types),
                company_repository: ConfigurableMockCompanyRepository::new(vec![]),
            }
        }

        /// 区間ごとの (乗車駅, 降車駅)。テストの駅は系統ごとに別の ID (系統 100 なら
        /// 1xx) なので、どの系統の区間かも表す
        fn leg_shapes(route: &ConnectedRoute) -> Vec<(u32, u32)> {
            route
                .legs
                .iter()
                .map(|leg| (leg.from_station.id, leg.to_station.id))
                .collect()
        }

        /// 乗降駅はまとめて引くが、その並びは経路の順ではない。どの組にも線路の
        /// 長さがあるとしても、乗降駅には付けない
        #[tokio::test]
        async fn test_get_connected_routes_leaves_track_distances_unset() {
            let mut interactor = create_connected_route_interactor();
            interactor.station_repository = interactor.station_repository.with_track_distance(1.0);

            let routes = interactor
                .get_connected_routes(1, 4, None, JourneySort::Recommended)
                .await
                .unwrap();

            assert!(!routes.is_empty());
            for leg in routes.iter().flat_map(|route| route.legs.iter()) {
                assert_eq!(leg.from_station.track_distance_from_previous, None);
                assert_eq!(leg.to_station.track_distance_from_previous, None);
            }
        }

        #[tokio::test]
        async fn test_get_connected_routes_returns_legs_on_real_line_groups() {
            let interactor = create_connected_route_interactor();

            let routes = interactor
                .get_connected_routes(1, 4, None, JourneySort::Recommended)
                .await
                .unwrap();

            assert_eq!(
                routes.iter().map(leg_shapes).collect::<Vec<_>>(),
                vec![vec![(101, 102), (202, 203), (303, 304)], vec![(501, 504)],],
                "the faster transfer route comes first and the direct detour is kept \
                 as the route with the fewest transfers; every leg carries the stations \
                 of the line group it rides"
            );
            let first_leg = &routes[0].legs[0];
            assert_eq!(first_leg.train_types[0].name, "種別100");
            assert_eq!(first_leg.from_station.group_id, 1);
            assert_eq!(first_leg.to_station.group_id, 2);
        }

        #[tokio::test]
        async fn test_get_connected_routes_lists_every_train_type_of_each_leg() {
            let interactor = create_connected_route_interactor();

            let routes = interactor
                .get_connected_routes(1, 4, None, JourneySort::Recommended)
                .await
                .unwrap();
            let transfer_route = &routes[0];
            let first_leg = &transfer_route.legs[0];

            // 各区間の一覧は routeTypes(乗車駅グループ, 降車駅グループ, 降車駅の路線)
            // と同じ結果・同じ並び
            for leg in &transfer_route.legs {
                let expected: Vec<model::TrainType> = interactor
                    .get_train_types(
                        leg.from_station.group_id,
                        leg.to_station.group_id,
                        Some(leg.to_station.line.as_ref().unwrap().id),
                    )
                    .await
                    .unwrap()
                    .into_iter()
                    .map(model::TrainType::from)
                    .collect();
                assert_eq!(leg.train_types, expected);
            }
            assert_eq!(
                first_leg
                    .train_types
                    .iter()
                    .map(|t| t.group_id)
                    .collect::<Vec<_>>(),
                vec![100, 600],
                "the parallel local that the search collapsed is listed"
            );
        }

        #[tokio::test]
        async fn test_get_connected_routes_sorts_by_arrival_time_or_transfer_count() {
            let interactor = create_connected_route_interactor();
            let shapes =
                |routes: Vec<ConnectedRoute>| routes.iter().map(leg_shapes).collect::<Vec<_>>();
            let transfer_route = vec![(101, 102), (202, 203), (303, 304)];
            let direct_route = vec![(501, 504)];

            let by_arrival = interactor
                .get_connected_routes(1, 4, None, JourneySort::ArrivalTime)
                .await
                .unwrap();
            assert_eq!(
                shapes(by_arrival),
                vec![transfer_route.clone(), direct_route.clone()],
                "the transfer route arrives earlier than the direct detour"
            );
            let by_transfers = interactor
                .get_connected_routes(1, 4, None, JourneySort::TransferCount)
                .await
                .unwrap();
            assert_eq!(
                shapes(by_transfers),
                vec![direct_route, transfer_route],
                "the direct detour needs no transfer, so it comes first"
            );
        }

        #[tokio::test]
        async fn test_get_connected_routes_filters_by_arriving_line() {
            let interactor = create_connected_route_interactor();

            // テストの駅は line_cd = line_group_cd
            let via_direct = interactor
                .get_connected_routes(1, 4, Some(500), JourneySort::Recommended)
                .await
                .unwrap();
            assert_eq!(
                via_direct.iter().map(leg_shapes).collect::<Vec<_>>(),
                vec![vec![(501, 504)]]
            );
            let via_transfer = interactor
                .get_connected_routes(1, 4, Some(300), JourneySort::Recommended)
                .await
                .unwrap();
            assert_eq!(via_transfer.len(), 1);
            assert_eq!(
                via_transfer[0]
                    .legs
                    .last()
                    .unwrap()
                    .to_station
                    .line
                    .as_ref()
                    .unwrap()
                    .id,
                300
            );
            assert!(interactor
                .get_connected_routes(1, 4, Some(100), JourneySort::Recommended)
                .await
                .unwrap()
                .is_empty());
        }

        #[tokio::test]
        async fn test_get_connected_routes_is_deterministic_and_handles_no_route() {
            let interactor = create_connected_route_interactor();

            let first = interactor
                .get_connected_routes(1, 4, None, JourneySort::Recommended)
                .await
                .unwrap();
            let second = interactor
                .get_connected_routes(1, 4, None, JourneySort::Recommended)
                .await
                .unwrap();
            assert_eq!(first, second);

            let backward = interactor
                .get_connected_routes(4, 1, None, JourneySort::Recommended)
                .await
                .unwrap();
            assert_eq!(
                backward.iter().map(leg_shapes).collect::<Vec<_>>(),
                vec![vec![(304, 303), (203, 202), (102, 101)], vec![(504, 501)],]
            );

            assert!(interactor
                .get_connected_routes(1, 99, None, JourneySort::Recommended)
                .await
                .unwrap()
                .is_empty());
            assert!(interactor
                .get_connected_routes(1, 1, None, JourneySort::Recommended)
                .await
                .unwrap()
                .is_empty());
        }
    }

    // ========================================
    // matches_transport_filter tests
    // ========================================

    mod matches_transport_filter_tests {
        use super::*;

        #[test]
        fn test_rail_filter_matches_rail_station() {
            assert!(matches_transport_filter(
                TransportType::Rail,
                TransportTypeFilter::Rail
            ));
        }

        #[test]
        fn test_rail_filter_rejects_bus_station() {
            assert!(!matches_transport_filter(
                TransportType::Bus,
                TransportTypeFilter::Rail
            ));
        }

        #[test]
        fn test_bus_filter_matches_bus_station() {
            assert!(matches_transport_filter(
                TransportType::Bus,
                TransportTypeFilter::Bus
            ));
        }

        #[test]
        fn test_bus_filter_rejects_rail_station() {
            assert!(!matches_transport_filter(
                TransportType::Rail,
                TransportTypeFilter::Bus
            ));
        }

        #[test]
        fn test_rail_and_bus_filter_matches_rail_station() {
            assert!(matches_transport_filter(
                TransportType::Rail,
                TransportTypeFilter::RailAndBus
            ));
        }

        #[test]
        fn test_rail_and_bus_filter_matches_bus_station() {
            assert!(matches_transport_filter(
                TransportType::Bus,
                TransportTypeFilter::RailAndBus
            ));
        }
    }

    // ========================================
    // filter_to_db_type tests
    // ========================================

    mod filter_to_db_type_tests {
        use super::*;

        #[test]
        fn test_rail_filter_returns_some_rail() {
            assert_eq!(
                filter_to_db_type(TransportTypeFilter::Rail),
                Some(TransportType::Rail)
            );
        }

        #[test]
        fn test_bus_filter_returns_some_bus() {
            assert_eq!(
                filter_to_db_type(TransportTypeFilter::Bus),
                Some(TransportType::Bus)
            );
        }

        #[test]
        fn test_rail_and_bus_filter_returns_none() {
            assert_eq!(filter_to_db_type(TransportTypeFilter::RailAndBus), None);
        }
    }

    // ========================================
    // get_routes tests
    // ========================================

    mod get_routes_tests {
        use super::*;
        use crate::domain::{
            entity::company::Company,
            error::DomainError,
            repository::{
                company_repository::CompanyRepository, line_repository::LineRepository,
                station_repository::StationRepository, train_type_repository::TrainTypeRepository,
            },
        };
        use crate::use_case::traits::query::QueryUseCase;
        use std::sync::Mutex;

        struct RouteMockStationRepository {
            stops: Vec<Station>,
        }

        #[async_trait::async_trait]
        impl StationRepository for RouteMockStationRepository {
            async fn get_route_stops(
                &self,
                _: u32,
                _: u32,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(self.stops.clone())
            }
            async fn find_by_id(&self, _: u32) -> Result<Option<Station>, DomainError> {
                Ok(None)
            }
            async fn get_by_id_vec(&self, _: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id(
                &self,
                _: u32,
                _: Option<u32>,
                _: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec(&self, _: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec_with_group_stations(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_coordinates(
                &self,
                _: f64,
                _: f64,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_bus_stops_near_stations(
                &self,
                _: &[(u32, f64, f64)],
                _: u32,
                _: f64,
            ) -> Result<Vec<(u32, Station)>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_route_stops_by_station_cd(
                &self,
                from: u32,
                to: u32,
                via: &[u32],
                _direction_id: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                self.get_route_stops(from, to, via).await
            }
        }

        /// `get_by_line_group_id_vec_for_routes`の呼び出し引数を記録し、
        /// 要求されたline_group_cdに属する路線だけを返すモック
        struct RouteMockLineRepository {
            lines: Vec<Line>,
            for_routes_calls: Mutex<Vec<Vec<u32>>>,
        }

        #[async_trait::async_trait]
        impl LineRepository for RouteMockLineRepository {
            async fn get_by_line_group_id_vec_for_routes(
                &self,
                line_group_id_vec: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                self.for_routes_calls
                    .lock()
                    .unwrap()
                    .push(line_group_id_vec.to_vec());
                Ok(self
                    .lines
                    .iter()
                    .filter(|line| {
                        line.line_group_cd
                            .is_some_and(|lgc| line_group_id_vec.contains(&(lgc as u32)))
                    })
                    .cloned()
                    .collect())
            }
            async fn get_by_line_group_id_vec(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn find_by_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn find_by_station_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn get_by_ids(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
        }

        struct RouteMockTrainTypeRepository;

        #[async_trait::async_trait]
        impl TrainTypeRepository for RouteMockTrainTypeRepository {
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn find_by_line_group_id_and_line_id(
                &self,
                _: u32,
                _: u32,
            ) -> Result<Option<TrainType>, DomainError> {
                Ok(None)
            }
            async fn find_by_line_group_id_and_line_id_vec(
                &self,
                _: &[(u32, u32)],
            ) -> Result<std::collections::HashMap<(u32, u32), TrainType>, DomainError> {
                Ok(std::collections::HashMap::new())
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id_vec(
                &self,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_types_by_station_id_vec(
                &self,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
        }

        struct RouteMockCompanyRepository;

        #[async_trait::async_trait]
        impl CompanyRepository for RouteMockCompanyRepository {
            async fn find_by_id_vec(&self, _: &[u32]) -> Result<Vec<Company>, DomainError> {
                Ok(vec![])
            }
        }

        /// 経路検索の停車駅行を作る。line_group_cdがある行は種別付き
        /// (type_idあり)として扱われる
        fn create_route_stop(
            station_cd: i32,
            station_g_cd: i32,
            line_cd: i32,
            line_group_cd: Option<i32>,
        ) -> Station {
            let mut stop = create_test_station(station_cd, station_g_cd, line_cd, line_group_cd);
            if line_group_cd.is_some() {
                stop.type_id = Some(station_cd);
                stop.type_cd = Some(1);
                stop.type_name = Some("急行".to_string());
                stop.type_name_k = Some("キュウコウ".to_string());
                stop.color = Some("#FF0000".to_string());
            }
            stop
        }

        fn create_route_line(line_cd: i32, line_group_cd: i32) -> Line {
            let mut line = create_test_line(line_cd);
            line.line_group_cd = Some(line_group_cd);
            line
        }

        fn build_interactor(
            stops: Vec<Station>,
            lines: Vec<Line>,
        ) -> QueryInteractor<
            RouteMockStationRepository,
            RouteMockLineRepository,
            RouteMockTrainTypeRepository,
            RouteMockCompanyRepository,
        > {
            QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: RouteMockStationRepository { stops },
                line_repository: RouteMockLineRepository {
                    lines,
                    for_routes_calls: Mutex::new(vec![]),
                },
                train_type_repository: RouteMockTrainTypeRepository,
                company_repository: RouteMockCompanyRepository,
            }
        }

        #[tokio::test]
        async fn test_get_routes_batches_line_fetch_and_filters_groups() {
            let stops = vec![
                // line_group 100: 発着駅(1, 3)を含む → 採用
                create_route_stop(1101, 1, 11, Some(100)),
                create_route_stop(1102, 2, 11, Some(100)),
                create_route_stop(1103, 3, 11, Some(100)),
                // line_group 200: 発着駅を含む → 採用
                create_route_stop(2101, 1, 22, Some(200)),
                create_route_stop(2103, 3, 22, Some(200)),
                // line_group 300: 発着駅を含まない → 除外
                create_route_stop(3105, 5, 33, Some(300)),
                create_route_stop(3106, 6, 33, Some(300)),
            ];
            let lines = vec![
                create_route_line(11, 100),
                create_route_line(12, 100),
                create_route_line(22, 200),
                create_route_line(33, 300),
            ];
            let interactor = build_interactor(stops, lines);

            let routes = interactor.get_routes(1, 3, None).await.unwrap();

            // 発着駅を含まないline_group 300は除外され、BTreeMapのキー順に並ぶ
            let route_ids: Vec<u32> = routes.iter().map(|r| r.id).collect();
            assert_eq!(route_ids, vec![100, 200]);

            // 路線の取得は経路候補ごとではなく一括1回で、
            // 除外されたグループ(300)のIDは要求されない
            {
                let calls = interactor.line_repository.for_routes_calls.lock().unwrap();
                assert_eq!(calls.len(), 1);
                let mut requested = calls[0].clone();
                requested.sort_unstable();
                assert_eq!(requested, vec![100, 200]);
            }

            // line_group 100の停車駅は種別を持ち、グループ内の路線(11, 12)が入る
            let route100 = routes.iter().find(|r| r.id == 100).unwrap();
            assert_eq!(route100.stops.len(), 3);
            for stop in &route100.stops {
                let tt = stop.train_type.as_ref().unwrap();
                assert_eq!(tt.group_id, 100);
                let mut line_ids: Vec<u32> = tt.lines.iter().map(|l| l.id).collect();
                line_ids.sort_unstable();
                assert_eq!(line_ids, vec![11, 12]);
            }

            // line_group 200の停車駅の種別にはグループ内の路線(22)だけが入る
            let route200 = routes.iter().find(|r| r.id == 200).unwrap();
            assert_eq!(route200.stops.len(), 2);
            for stop in &route200.stops {
                let tt = stop.train_type.as_ref().unwrap();
                assert_eq!(tt.group_id, 200);
                let line_ids: Vec<u32> = tt.lines.iter().map(|l| l.id).collect();
                assert_eq!(line_ids, vec![22]);
            }
        }

        #[tokio::test]
        async fn test_get_routes_excludes_group_with_only_one_endpoint() {
            let stops = vec![
                // line_group 100: 発着駅(1, 3)の両方を含む → 採用
                create_route_stop(1101, 1, 11, Some(100)),
                create_route_stop(1103, 3, 11, Some(100)),
                // line_group 400: 出発駅しか含まない → 除外
                create_route_stop(4101, 1, 44, Some(400)),
                create_route_stop(4104, 4, 44, Some(400)),
                // line_group 500: 到着駅しか含まない → 除外
                create_route_stop(5103, 3, 55, Some(500)),
                create_route_stop(5105, 5, 55, Some(500)),
            ];
            let lines = vec![
                create_route_line(11, 100),
                create_route_line(44, 400),
                create_route_line(55, 500),
            ];
            let interactor = build_interactor(stops, lines);

            let routes = interactor.get_routes(1, 3, None).await.unwrap();

            let route_ids: Vec<u32> = routes.iter().map(|r| r.id).collect();
            assert_eq!(route_ids, vec![100]);
        }

        #[tokio::test]
        async fn test_get_routes_returns_empty_when_no_group_includes_endpoints() {
            let stops = vec![
                create_route_stop(3105, 5, 33, Some(300)),
                create_route_stop(3106, 6, 33, Some(300)),
            ];
            let lines = vec![create_route_line(33, 300)];
            let interactor = build_interactor(stops, lines);

            let routes = interactor.get_routes(1, 3, None).await.unwrap();

            assert!(routes.is_empty());
        }
    }

    /// `get_train_route` は要求された区間ぶんだけ付帯情報を組み立てる。
    /// 系統全体へ付けてから切り出していた頃は、3 駅を要求しても系統の全駅を
    /// 組み立てていた。区間の長さに費用が比例することをここで固定する。
    mod get_train_route_tests {
        use super::*;
        use crate::domain::{
            entity::company::Company,
            error::DomainError,
            repository::{
                company_repository::CompanyRepository, line_repository::LineRepository,
                station_repository::StationRepository, train_type_repository::TrainTypeRepository,
            },
        };
        use std::sync::{Arc, Mutex};

        /// 呼び出し内容の記録。テスト側と repository で共有する。
        #[derive(Clone, Default)]
        struct Calls {
            enriched_group_ids: Arc<Mutex<Vec<Vec<u32>>>>,
            bus_coord_counts: Arc<Mutex<Vec<usize>>>,
            bus_radii: Arc<Mutex<Vec<f64>>>,
        }

        /// 系統の停車駅を返し、付帯情報の付与で要求された駅グループ ID を記録する
        struct RecordingStationRepository {
            line_group_stations: Vec<Station>,
            /// get_by_line_id (lineStations) が返す駅
            line_stations: Vec<Station>,
            calls: Calls,
        }

        #[async_trait::async_trait]
        impl StationRepository for RecordingStationRepository {
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(self.line_group_stations.clone())
            }
            /// station_cd が連続する組にだけ、組ごとに違う長さを返す
            /// ((1000, 1001) は 100m、(1001, 1002) は 101m…)。(1005, 1006) は線路の
            /// データが無い組とする。
            async fn get_track_distances(
                &self,
                pairs: &[(u32, u32)],
            ) -> Result<Vec<Option<f64>>, DomainError> {
                Ok(pairs
                    .iter()
                    .map(|&(a, b)| {
                        let low = a.min(b);
                        (a.abs_diff(b) == 1 && low != 1005).then(|| f64::from(low - 900))
                    })
                    .collect())
            }
            async fn get_by_station_group_id_vec(
                &self,
                ids: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                self.calls
                    .enriched_group_ids
                    .lock()
                    .unwrap()
                    .push(ids.to_vec());
                Ok(self
                    .line_group_stations
                    .iter()
                    .chain(self.line_stations.iter())
                    .filter(|s| ids.contains(&(s.station_g_cd as u32)))
                    .cloned()
                    .collect())
            }
            async fn get_bus_stops_near_stations(
                &self,
                coords: &[(u32, f64, f64)],
                _: u32,
                radius_meters: f64,
            ) -> Result<Vec<(u32, Station)>, DomainError> {
                self.calls
                    .bus_coord_counts
                    .lock()
                    .unwrap()
                    .push(coords.len());
                self.calls.bus_radii.lock().unwrap().push(radius_meters);
                Ok(vec![])
            }
            async fn find_by_id(&self, _: u32) -> Result<Option<Station>, DomainError> {
                Ok(None)
            }
            /// 本物と同じく、指定された ID の順に返す
            async fn get_by_id_vec(&self, ids: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(ids
                    .iter()
                    .filter_map(|&id| {
                        self.line_group_stations
                            .iter()
                            .find(|s| s.station_cd as u32 == id)
                            .cloned()
                    })
                    .collect())
            }
            async fn get_by_line_id(
                &self,
                _: u32,
                _: Option<u32>,
                _: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(self.line_stations.clone())
            }
            async fn get_by_line_id_vec(&self, _: &[u32]) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_id_vec_with_group_stations(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_coordinates(
                &self,
                _: f64,
                _: f64,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
                _: Option<u32>,
                _: Option<TransportType>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_route_stops(
                &self,
                _: u32,
                _: u32,
                _: &[u32],
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
            async fn get_route_stops_by_station_cd(
                &self,
                _: u32,
                _: u32,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<Station>, DomainError> {
                Ok(vec![])
            }
        }

        struct StubLineRepository;

        #[async_trait::async_trait]
        impl LineRepository for StubLineRepository {
            async fn find_by_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn find_by_station_id(&self, _: u32) -> Result<Option<Line>, DomainError> {
                Ok(None)
            }
            async fn get_by_ids(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_group_id_vec_no_types(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(&self, _: &[u32]) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec_for_routes(
                &self,
                _: &[u32],
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_name(
                &self,
                _: String,
                _: Option<u32>,
            ) -> Result<Vec<Line>, DomainError> {
                Ok(vec![])
            }
        }

        /// 区間内の駅に種別を付ける。速度プロファイルを各停から引き上げるのは
        /// LimitedExpress (4) と HighSpeedRapid (5) だけなので、特急を返す。
        struct StubTrainTypeRepository;

        #[async_trait::async_trait]
        impl TrainTypeRepository for StubTrainTypeRepository {
            async fn get_types_by_station_id_vec(
                &self,
                station_id_vec: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(station_id_vec
                    .iter()
                    .map(|&cd| TrainType {
                        id: Some(cd as i32),
                        station_cd: Some(cd as i32),
                        type_cd: Some(1),
                        line_group_cd: Some(1000),
                        pass: None,
                        type_name: "特急".to_string(),
                        type_name_k: "トッキュウ".to_string(),
                        type_name_r: None,
                        type_name_zh: None,
                        type_name_ko: None,
                        color: "#FF0000".to_string(),
                        direction: None,
                        kind: Some(4),
                        line: None,
                        lines: vec![],
                    })
                    .collect())
            }
            async fn get_by_line_group_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id(&self, _: u32) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_station_id_vec(
                &self,
                _: &[u32],
                _: Option<u32>,
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn get_by_line_group_id_vec(
                &self,
                _: &[u32],
            ) -> Result<Vec<TrainType>, DomainError> {
                Ok(vec![])
            }
            async fn find_by_line_group_id_and_line_id(
                &self,
                _: u32,
                _: u32,
            ) -> Result<Option<TrainType>, DomainError> {
                Ok(None)
            }
            async fn find_by_line_group_id_and_line_id_vec(
                &self,
                _: &[(u32, u32)],
            ) -> Result<std::collections::HashMap<(u32, u32), TrainType>, DomainError> {
                Ok(std::collections::HashMap::new())
            }
        }

        struct StubCompanyRepository;

        #[async_trait::async_trait]
        impl CompanyRepository for StubCompanyRepository {
            async fn find_by_id_vec(&self, _: &[u32]) -> Result<Vec<Company>, DomainError> {
                Ok(vec![])
            }
        }

        type TestInteractor = QueryInteractor<
            RecordingStationRepository,
            StubLineRepository,
            StubTrainTypeRepository,
            StubCompanyRepository,
        >;

        /// 20 駅の系統を作る。うち 1 駅おきに通過駅を混ぜる。
        fn build_line_group(len: i32) -> Vec<Station> {
            (0..len)
                .map(|i| {
                    let cd = 1000 + i;
                    let mut station = create_test_station(cd, 2000 + i, 10, Some(1000));
                    // 在来線 (LineType::Normal)。新幹線だと路線側の上限が種別の
                    // 下限を上回るため、種別の有無で速度が変わらない
                    station.line_type = Some(2);
                    // 東京駅から北へ 1km 刻みに並べる
                    station.lat = 35.6812 + f64::from(i) * 0.009;
                    station.lon = 139.7671;
                    if i % 2 == 1 {
                        station.stop_condition = StopCondition::Not;
                        station.pass = Some(1);
                    }
                    station
                })
                .collect()
        }

        fn build_interactor(stations: Vec<Station>) -> (TestInteractor, Calls) {
            let calls = Calls::default();
            let interactor = QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: RecordingStationRepository {
                    line_group_stations: stations,
                    line_stations: vec![],
                    calls: calls.clone(),
                },
                line_repository: StubLineRepository,
                train_type_repository: StubTrainTypeRepository,
                company_repository: StubCompanyRepository,
            };
            (interactor, calls)
        }

        /// lineStations (get_by_line_id) の駅を返す interactor
        fn build_line_interactor(stations: Vec<Station>) -> TestInteractor {
            QueryInteractor {
                fields: Default::default(),
                station_fields: Default::default(),
                station_repository: RecordingStationRepository {
                    line_group_stations: vec![],
                    line_stations: stations,
                    calls: Calls::default(),
                },
                line_repository: StubLineRepository,
                train_type_repository: StubTrainTypeRepository,
                company_repository: StubCompanyRepository,
            }
        }

        /// get_by_line_id が系統を選べたときの駅 (系統の停車駅として sst_id が付く)
        fn build_typed_line_stations(len: i32) -> Vec<Station> {
            build_line_group(len)
                .into_iter()
                .map(|mut station| {
                    station.sst_id = Some(station.station_cd);
                    station
                })
                .collect()
        }

        /// 種別を選ばずに lineStations で駅を取るクライアントは、駅の種別から
        /// trainRoute の lineGroupId を得る。stationId が無くても系統の種別を付ける
        #[tokio::test]
        async fn line_stations_carry_the_line_group_without_station_id() {
            let interactor = build_line_interactor(build_typed_line_stations(4));

            let stations = interactor
                .get_stations_by_line_id(10, None, None, TransportTypeFilter::RailAndBus)
                .await
                .unwrap();

            assert_eq!(stations.len(), 4);
            for station in &stations {
                let train_type = station.train_type.as_ref().expect("種別が付いていない");
                assert_eq!(train_type.line_group_cd, Some(1000));
            }
        }

        /// 系統を選べない路線では、駅が別の系統に属していても種別を付けない
        #[tokio::test]
        async fn typeless_line_stations_stay_typeless_without_station_id() {
            // build_line_group の駅は line_group_cd を持つが、系統の停車駅ではない (sst_id なし)
            let interactor = build_line_interactor(build_line_group(4));

            let stations = interactor
                .get_stations_by_line_id(10, None, None, TransportTypeFilter::RailAndBus)
                .await
                .unwrap();

            assert_eq!(stations.len(), 4);
            assert!(stations.iter().all(|s| s.train_type.is_none()));
        }

        #[tokio::test]
        async fn line_stations_carry_the_line_group_of_the_station_id() {
            let interactor = build_line_interactor(build_typed_line_stations(4));

            let stations = interactor
                .get_stations_by_line_id(10, Some(1001), None, TransportTypeFilter::RailAndBus)
                .await
                .unwrap();

            assert!(stations.iter().all(|s| s.train_type.is_some()));
        }

        /// 線路の長さは返す並びで直前にある駅からのもの。先頭の駅と、データの無い
        /// 組は None
        #[tokio::test]
        async fn line_group_stations_carry_track_distances_in_order() {
            let (interactor, _) = build_interactor(build_line_group(7));

            let stations = interactor
                .get_stations_by_line_group_id(1000, TransportTypeFilter::RailAndBus)
                .await
                .unwrap();

            let distances: Vec<Option<f64>> = stations
                .iter()
                .map(|s| s.track_distance_from_previous)
                .collect();
            assert_eq!(
                distances,
                vec![
                    None,
                    Some(100.0),
                    Some(101.0),
                    Some(102.0),
                    Some(103.0),
                    Some(104.0),
                    None
                ]
            );
        }

        #[tokio::test]
        async fn line_stations_carry_track_distances() {
            let interactor = build_line_interactor(build_typed_line_stations(3));

            let stations = interactor
                .get_stations_by_line_id(10, None, None, TransportTypeFilter::RailAndBus)
                .await
                .unwrap();

            let distances: Vec<Option<f64>> = stations
                .iter()
                .map(|s| s.track_distance_from_previous)
                .collect();
            assert_eq!(distances, vec![None, Some(100.0), Some(101.0)]);
        }

        /// stations(ids) は指定した ID の順で隣り合う組の長さを返す。逆向きの並びも
        /// その向きで引き、途中の駅を省いた組とデータの無い組は None
        #[tokio::test]
        async fn stations_by_ids_carry_track_distances_in_the_requested_order() {
            let (interactor, _) = build_interactor(build_line_group(7));

            let stations = interactor
                .get_stations_by_id_vec(
                    &[1003, 1002, 1001, 1005, 1006],
                    TransportTypeFilter::RailAndBus,
                )
                .await
                .unwrap();

            let ids: Vec<i32> = stations.iter().map(|s| s.station_cd).collect();
            assert_eq!(ids, vec![1003, 1002, 1001, 1005, 1006]);
            let distances: Vec<Option<f64>> = stations
                .iter()
                .map(|s| s.track_distance_from_previous)
                .collect();
            assert_eq!(distances, vec![None, Some(102.0), Some(101.0), None, None]);
        }

        /// 逆向きに切り出した区間では、進む向きで直前の駅からの長さになる
        #[tokio::test]
        async fn train_route_track_distances_follow_the_travel_direction() {
            let (interactor, _) = build_interactor(build_line_group(20));

            let segments = interactor
                .get_train_route(1004, 1002, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap();

            let distances: Vec<Option<f64>> = segments
                .iter()
                .map(|s| s.station.as_ref().unwrap().track_distance_from_previous)
                .collect();
            assert_eq!(distances, vec![None, Some(103.0), Some(102.0)]);
        }

        #[tokio::test]
        async fn enriches_only_the_requested_range() {
            let (interactor, calls) = build_interactor(build_line_group(20));

            let segments = interactor
                .get_train_route(1002, 1004, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap();

            assert_eq!(segments.len(), 3);
            let enriched = calls.enriched_group_ids.lock().unwrap();
            assert_eq!(enriched.len(), 1);
            // 系統は 20 駅だが、付帯情報を求めたのは要求された 3 駅ぶんだけ
            assert_eq!(enriched[0], vec![2002, 2003, 2004]);
            // 近傍バス停の検索も同じ 3 駅ぶん
            assert_eq!(*calls.bus_coord_counts.lock().unwrap(), vec![3]);
        }

        #[tokio::test]
        async fn returns_the_range_reversed_when_going_backwards() {
            let (interactor, calls) = build_interactor(build_line_group(20));

            let segments = interactor
                .get_train_route(1004, 1002, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap();

            let ids: Vec<u32> = segments
                .iter()
                .filter_map(|s| s.station.as_ref().map(|st| st.id))
                .collect();
            assert_eq!(ids, vec![1004, 1003, 1002]);
            assert_eq!(
                calls.enriched_group_ids.lock().unwrap()[0],
                vec![2002, 2003, 2004]
            );
        }

        /// 付帯情報 (列車種別) が区間の駅に載っていること。載っていないと
        /// 速度プロファイルが各停へ落ちる。
        #[tokio::test]
        async fn keeps_train_type_driven_speed_profile() {
            let (interactor, _) = build_interactor(build_line_group(20));

            let segments = interactor
                .get_train_route(1002, 1006, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap();

            assert_eq!(segments.len(), 5);
            // 端点は必ず停車、内側の奇数番は通過
            assert!(segments[0].stops);
            assert!(!segments[1].stops);
            assert!(segments[4].stops);
            // 先頭は起点なので前駅からの距離は 0
            assert_eq!(segments[0].distance_from_previous, 0.0);
            assert!(segments[1].distance_from_previous > 0.0);

            // 通過駅の無い同じ区間と比べる。通過駅が無ければ優等種別でも各停
            // 扱いになるので、速度に差が出るはず。単に max_speed が正である
            // ことだけを見ると、種別が付与されなくてもテストが通ってしまう。
            let mut all_stops = build_line_group(20);
            for station in all_stops.iter_mut() {
                station.stop_condition = StopCondition::All;
                station.pass = None;
            }
            let (local_interactor, _) = build_interactor(all_stops);
            let local_segments = local_interactor
                .get_train_route(1002, 1006, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap();

            let top = |segments: &[model::TrainRouteSegment]| {
                segments
                    .iter()
                    .map(|s| s.max_speed)
                    .fold(f64::MIN, f64::max)
            };
            assert!(
                top(&segments) > top(&local_segments),
                "優等種別の速度が使われていない (優等 {} / 各停 {})",
                top(&segments),
                top(&local_segments)
            );
        }

        /// Legacy は到着・出発の見込みを返さない。区間の値は追加前と同じ規則
        /// (resolve_speed_profile) のまま。
        #[tokio::test]
        async fn legacy_model_returns_no_estimate() {
            let (interactor, _) = build_interactor(build_line_group(20));
            let segments = interactor
                .get_train_route(1002, 1006, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap();
            assert!(segments.iter().all(|s| {
                s.arrival_cumulative_minutes.is_none() && s.departure_cumulative_minutes.is_none()
            }));
            // 加減速は追加時点 (#1568) の在来線の値
            assert!(segments
                .iter()
                .all(|s| s.max_acceleration == 0.83 && s.max_deceleration == 0.69));
        }

        /// Estimated は、同じ駅列を系統全体で較正し、系統の線路の長さと求め直した
        /// 較正 (`SpeedCalibration::Recalibrated`) を渡した到着時間推定の値を返す。
        #[tokio::test]
        async fn estimated_model_follows_the_arrival_estimation() {
            let group = build_line_group(20);
            let (interactor, _) = build_interactor(group.clone());
            let segments = interactor
                .get_train_route(1002, 1006, Some(1000), model::TrainRouteModel::Estimated)
                .await
                .unwrap();

            let slice: Vec<&Station> = group[2..=6].iter().collect();
            let whole: Vec<&Station> = group.iter().collect();
            let params = arrival_estimation_params();
            let track = interactor.track_distances_of(&whole).await.unwrap();
            assert!(
                !track.is_empty(),
                "前提: テスト用の repository は線路の長さを返す"
            );
            let expected =
                estimate_arrival_minutes_with_track(&slice, &whole, &params, Some(&track));

            assert_eq!(segments.len(), expected.len());
            for (segment, stop) in segments.iter().zip(&expected) {
                assert_eq!(segment.stops, stop.stops_here);
                assert_eq!(
                    segment.arrival_cumulative_minutes,
                    Some(stop.cumulative_minutes)
                );
                assert_eq!(
                    segment.departure_cumulative_minutes,
                    Some(stop.departure_cumulative_minutes)
                );
                assert_eq!(segment.max_speed, stop.max_speed_kmh / 3.6);
                assert_eq!(segment.max_acceleration, params.accel);
                assert_eq!(segment.max_deceleration, params.decel);
            }
            // 通過駅があり、終点の到着は 0 より後
            assert!(segments.iter().any(|s| !s.stops));
            assert!(segments.last().unwrap().arrival_cumulative_minutes.unwrap() > 0.0);
        }

        /// バスの駅を含む経路は推定のモデルの対象外なので、Estimated でも
        /// Legacy と同じ値を返す。
        #[tokio::test]
        async fn estimated_model_leaves_bus_routes_as_legacy() {
            let mut group = build_line_group(8);
            for station in group.iter_mut() {
                station.transport_type = TransportType::Bus;
            }
            let (interactor, _) = build_interactor(group.clone());
            let legacy = interactor
                .get_train_route(1001, 1005, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap();
            let (interactor, _) = build_interactor(group);
            let estimated = interactor
                .get_train_route(1001, 1005, Some(1000), model::TrainRouteModel::Estimated)
                .await
                .unwrap();
            assert_eq!(estimated, legacy);
        }

        /// 近傍バス停の探索半径には、駅グループの代表座標と各駅の座標の隔たりを
        /// 足す。足さないと、代表からは 300m を超えるが同じグループの別の駅からは
        /// 300m 以内、というバス停を取りこぼす。
        #[tokio::test]
        async fn widens_the_bus_search_radius_by_the_station_group_offset() {
            let mut stations = build_line_group(4);
            // 3 駅目を 1 駅目と同じ駅グループにし、150m ほど離して置く
            stations[2].station_g_cd = stations[0].station_g_cd;
            stations[2].lat = stations[0].lat + 0.00135;
            stations[2].lon = stations[0].lon;
            let offset = haversine_distance(
                stations[0].lat,
                stations[0].lon,
                stations[2].lat,
                stations[2].lon,
            );
            assert!(offset > 100.0, "前提: 2 駅は 100m 以上離れている");
            let (interactor, calls) = build_interactor(stations);

            interactor
                .get_train_route(1000, 1003, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap();

            let radii = calls.bus_radii.lock().unwrap();
            assert_eq!(radii.len(), 1);
            assert!(
                (radii[0] - (NEARBY_BUS_STOP_RADIUS_METERS + offset)).abs() < 1e-6,
                "探索半径 {} が 300m + 代表座標からの隔たり {offset} になっていない",
                radii[0]
            );
        }

        #[tokio::test]
        async fn errors_when_the_station_is_not_on_the_route() {
            let (interactor, _) = build_interactor(build_line_group(20));

            let err = interactor
                .get_train_route(1002, 9999, Some(1000), model::TrainRouteModel::Legacy)
                .await
                .unwrap_err();

            assert!(matches!(err, UseCaseError::NotFound { .. }));
        }

        #[tokio::test]
        async fn errors_when_the_line_group_is_unspecified() {
            let (interactor, _) = build_interactor(build_line_group(20));

            let err = interactor
                .get_train_route(1002, 1004, None, model::TrainRouteModel::Legacy)
                .await
                .unwrap_err();

            assert!(matches!(err, UseCaseError::NotFound { .. }));
        }
    }
}
