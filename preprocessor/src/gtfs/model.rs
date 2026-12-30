//! GTFS の中間表現。
//!
//! 統合処理が実際に読む列だけを持たせてある
//! (calendar / shapes / feed_info / agencies は出力に一切効かないので取り込まない)。
//!
//! 主キーの重複は先勝ちで捨てる。

use std::collections::{HashMap, HashSet};

use crate::warn;

#[derive(Debug, Clone)]
pub struct Route {
    pub route_id: String,
    pub agency_id: Option<String>,
    /// 複数事業者を含む GTFS で routes.txt の agency_id から引いたコード。
    pub company_cd: Option<i32>,
    pub route_short_name: Option<String>,
    pub route_long_name: Option<String>,
    /// GTFS の translations.txt に収録された英語表示名。
    pub route_long_name_r: Option<String>,
    pub route_type: i32,
    pub route_color: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Stop {
    pub prefecture_fallback: Option<i32>,
    pub stop_id: String,
    pub stop_name: String,
    pub stop_name_k: Option<String>,
    pub stop_name_r: Option<String>,
    pub stop_name_zh: Option<String>,
    pub stop_name_ko: Option<String>,
    pub stop_lat: f64,
    pub stop_lon: f64,
    pub platform_code: Option<String>,
    /// 空文字は取り込み時に `None` へ寄せる。親子関係を持つフィードだけが値を持つ。
    pub parent_station: Option<String>,
}

impl Stop {
    /// 物理的な停留所を表す ID。親があれば親、無ければ自分。
    pub fn parent_stop_id(&self) -> &str {
        self.parent_station.as_deref().unwrap_or(&self.stop_id)
    }
}

#[derive(Debug, Clone)]
pub struct Trip {
    pub trip_id: String,
    pub route_id: String,
    pub trip_headsign: Option<String>,
    pub direction_id: Option<i32>,
    pub shape_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StopTime {
    pub trip_id: String,
    pub stop_id: String,
    pub stop_sequence: i32,
    pub shape_dist_traveled: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushStopTimeResult {
    Inserted,
    InvalidReference,
    Duplicate,
}

/// 取り込んだ GTFS 一式。行の並びは取り込み順を保つ。
#[derive(Default)]
pub struct GtfsData {
    pub routes: Vec<Route>,
    pub stops: Vec<Stop>,
    pub trips: Vec<Trip>,
    pub stop_times: Vec<StopTime>,

    route_ids: HashSet<String>,
    stop_ids: HashSet<String>,
    trip_ids: HashSet<String>,
    /// (trip_id, stop_sequence) の一意制約。
    stop_time_keys: HashSet<(String, i32)>,
}

impl GtfsData {
    /// 指定した路線・便・停車時刻と、運行パターンに使われなくなった停留所を除外する。
    pub(super) fn exclude_routes(&mut self, excluded: &HashSet<String>) {
        if self.route_ids.is_disjoint(excluded) {
            return;
        }
        self.exclude_service(excluded, &HashSet::new());
    }

    /// 指定路線の停車時刻だけを除外する。他路線での停車・停留所定義は維持する。
    pub(super) fn exclude_route_stops(
        &mut self,
        routes: &HashSet<String>,
        stops: &HashSet<String>,
    ) {
        let trips: HashSet<_> = self
            .trips
            .iter()
            .filter(|trip| routes.contains(&trip.route_id))
            .map(|trip| trip.trip_id.as_str())
            .collect();
        self.stop_times.retain(|time| {
            if trips.contains(time.trip_id.as_str()) && stops.contains(&time.stop_id) {
                self.stop_time_keys
                    .remove(&(time.trip_id.clone(), time.stop_sequence));
                false
            } else {
                true
            }
        });
    }

    /// 指定便を除外し、そのために全便がなくなった路線だけを除外する。
    pub(super) fn exclude_trips(&mut self, excluded: &HashSet<String>) {
        if self.trip_ids.is_disjoint(excluded) {
            return;
        }
        let mut affected = HashSet::new();
        let mut surviving = HashSet::new();
        for trip in &self.trips {
            if excluded.contains(&trip.trip_id) {
                affected.insert(trip.route_id.as_str());
            } else {
                surviving.insert(trip.route_id.as_str());
            }
        }
        let empty_routes = affected
            .difference(&surviving)
            .map(|id| (*id).to_owned())
            .collect();
        self.exclude_service(&empty_routes, excluded);
    }

    fn exclude_service(
        &mut self,
        excluded_routes: &HashSet<String>,
        excluded_trips: &HashSet<String>,
    ) {
        let previously_used: HashSet<_> = self
            .stops_with_parents(self.stop_times.iter().map(|time| time.stop_id.as_str()))
            .into_iter()
            .map(str::to_owned)
            .collect();
        self.routes
            .retain(|route| !excluded_routes.contains(&route.route_id));
        self.route_ids.retain(|id| !excluded_routes.contains(id));
        self.trips.retain(|trip| {
            if excluded_routes.contains(&trip.route_id) || excluded_trips.contains(&trip.trip_id) {
                self.trip_ids.remove(&trip.trip_id);
                false
            } else {
                true
            }
        });
        self.stop_times
            .retain(|time| self.trip_ids.contains(&time.trip_id));
        self.stop_time_keys
            .retain(|(trip_id, _)| self.trip_ids.contains(trip_id));

        let still_used =
            self.stops_with_parents(self.stop_times.iter().map(|time| time.stop_id.as_str()));
        let retained = self.stops.iter().filter_map(|stop| {
            let id = stop.stop_id.as_str();
            (still_used.contains(id) || !previously_used.contains(id)).then_some(id)
        });
        let retained: HashSet<_> = self
            .stops_with_parents(retained)
            .into_iter()
            .map(str::to_owned)
            .collect();
        self.stops.retain(|stop| retained.contains(&stop.stop_id));
        self.stop_ids.retain(|id| retained.contains(id));
    }

    fn stops_with_parents<'a>(&'a self, ids: impl Iterator<Item = &'a str>) -> HashSet<&'a str> {
        let parents = self.parent_stop_ids();
        let mut retained = HashSet::new();
        for mut id in ids {
            while retained.insert(id) {
                let Some(&parent) = parents.get(id) else {
                    break;
                };
                id = parent;
            }
        }
        retained
    }

    /// 検証済みのフィードを取り込み順の末尾に追加する。
    pub(super) fn append_feed(&mut self, feed: Self) {
        for route in feed.routes {
            self.push_route(route);
        }
        for stop in feed.stops {
            self.push_stop(stop);
        }
        for trip in feed.trips {
            self.push_trip(trip);
        }
        for time in feed.stop_times {
            self.push_stop_time(time);
        }
    }

    pub fn push_route(&mut self, route: Route) {
        if self.route_ids.insert(route.route_id.clone()) {
            self.routes.push(route);
        }
    }

    /// 便が設定されていない路線を停車順の検証前に外す。
    pub(super) fn drop_routes_without_trips(&mut self) {
        self.drop_routes_without_trips_if(|_| true);
    }

    pub(super) fn drop_routes_without_trips_if(&mut self, allowed: impl Fn(&str) -> bool) {
        let routes_with_trips: HashSet<_> = self
            .trips
            .iter()
            .map(|trip| trip.route_id.as_str())
            .collect();
        self.routes.retain(|route| {
            if routes_with_trips.contains(route.route_id.as_str()) || !allowed(&route.route_id) {
                return true;
            }
            self.route_ids.remove(&route.route_id);
            crate::info!("便のない路線 {} を取り込みから外した", route.route_id);
            false
        });
    }

    pub fn push_stop(&mut self, stop: Stop) {
        if self.stop_ids.insert(stop.stop_id.clone()) {
            self.stops.push(stop);
        }
    }

    pub fn has_trip(&self, trip_id: &str) -> bool {
        self.trip_ids.contains(trip_id)
    }

    /// 参照先の route が無い trip は取り込まない (外部キー相当)。
    pub fn push_trip(&mut self, trip: Trip) {
        if !self.route_ids.contains(&trip.route_id) {
            warn!(
                "trip {} の route_id {} が routes に無いため捨てる",
                trip.trip_id, trip.route_id
            );
            return;
        }
        if self.trip_ids.insert(trip.trip_id.clone()) {
            self.trips.push(trip);
        }
    }

    /// 参照先の trip / stop が無い行と、便内で停車順が重複する行は取り込まない。
    pub fn push_stop_time(&mut self, stop_time: StopTime) -> PushStopTimeResult {
        if !self.trip_ids.contains(&stop_time.trip_id)
            || !self.stop_ids.contains(&stop_time.stop_id)
        {
            return PushStopTimeResult::InvalidReference;
        }
        let key = (stop_time.trip_id.clone(), stop_time.stop_sequence);
        if self.stop_time_keys.insert(key) {
            self.stop_times.push(stop_time);
            PushStopTimeResult::Inserted
        } else {
            PushStopTimeResult::Duplicate
        }
    }

    pub fn has_stop(&self, stop_id: &str) -> bool {
        self.stop_ids.contains(stop_id)
    }

    /// 参照先が存在しない `parent_station` を取り除く。
    ///
    /// GTFS は親が子より後に現れてもよいので、全フィードを読み終えてから見る。
    /// 残したままだと、駅として書き出されない停留所 ID を停車駅として
    /// 参照する行ができてしまう。
    pub fn drop_dangling_parents(&mut self) {
        let known = self.stop_ids.clone();
        let mut dropped = 0usize;
        for stop in &mut self.stops {
            if let Some(parent) = stop.parent_station.as_deref() {
                if !known.contains(parent) {
                    warn!(
                        "停留所 {} の parent_station {parent} が stops に無いため無視する",
                        stop.stop_id
                    );
                    stop.parent_station = None;
                    dropped += 1;
                }
            }
        }
        if dropped > 0 {
            warn!("参照先の無い parent_station を {dropped} 件外した");
        }
    }

    /// stop_id -> 物理停留所 ID の索引。
    pub fn parent_stop_ids(&self) -> HashMap<&str, &str> {
        self.stops
            .iter()
            .map(|stop| (stop.stop_id.as_str(), stop.parent_stop_id()))
            .collect()
    }

    /// trip_id -> stop_sequence 昇順の stop_times。
    pub fn stop_times_by_trip(&self) -> HashMap<&str, Vec<&StopTime>> {
        index_stop_times_by_trip(&self.stop_times)
    }
}

pub(super) fn index_stop_times_by_trip(stop_times: &[StopTime]) -> HashMap<&str, Vec<&StopTime>> {
    let mut map: HashMap<&str, Vec<&StopTime>> = HashMap::new();
    for stop_time in stop_times {
        map.entry(stop_time.trip_id.as_str())
            .or_default()
            .push(stop_time);
    }
    for times in map.values_mut() {
        times.sort_by_key(|time| time.stop_sequence);
    }
    map
}
