//! GTFS / ODPT の取り込み。

pub mod feed;
pub mod integrate;
pub mod model;
pub mod odpt;
pub mod parse;
mod prefecture;
mod registered;

use std::collections::{HashMap, HashSet};

use anyhow::{bail, ensure, Result};

use crate::warn;
use feed::GtfsFeed;
use model::GtfsData;

/// 従来のフィードを読み込み、取得や解析に失敗した場合は警告する。
fn load_gtfs_feed(data: &mut GtfsData, feed: &GtfsFeed) {
    if let Err(e) = feed::download(feed) {
        warn!("{} の取得に失敗: {e}。このフィードを飛ばす", feed.name);
        return;
    }
    if let Err(e) = parse::load_feed(data, feed, false) {
        warn!("{} の読み込みに失敗: {e}。このフィードを飛ばす", feed.name);
    }
}

/// フィードを一時データに読み込み、全路線に停車順がある場合にだけ返す。
fn read_complete_feed(feed: &GtfsFeed, prepare: impl FnOnce(&mut GtfsData)) -> Option<GtfsData> {
    read_complete_feed_prepared(feed, || feed::download(feed), prepare)
}

fn read_complete_feed_prepared(
    feed: &GtfsFeed,
    prepare_files: impl FnOnce() -> Result<()>,
    prepare: impl FnOnce(&mut GtfsData),
) -> Option<GtfsData> {
    let mut data = GtfsData::default();
    if let Err(error) = prepare_files()
        .and_then(|()| parse::load_feed(&mut data, feed, true))
        .and_then(|()| {
            prepare(&mut data);
            verify_patterns(&data)
        })
    {
        warn!(
            "{} の読み込みに失敗: {error}。このフィードを飛ばす",
            feed.name
        );
        return None;
    }
    Some(data)
}

/// 路線ごとに、停車時刻に結び付く便があることを確認する。
fn verify_patterns(data: &GtfsData) -> Result<()> {
    let trips_with_stops: HashSet<_> = data
        .stop_times
        .iter()
        .map(|time| time.trip_id.as_str())
        .collect();
    let served_routes: HashSet<_> = data
        .trips
        .iter()
        .filter(|trip| trips_with_stops.contains(trip.trip_id.as_str()))
        .map(|trip| trip.route_id.as_str())
        .collect();
    ensure!(
        !data.routes.is_empty()
            && data
                .routes
                .iter()
                .all(|route| served_routes.contains(route.route_id.as_str())),
        "有効な停車順がない路線がある"
    );
    Ok(())
}

/// 2026-12-13 に運行を終了した西東京バス奥12の直通を、旧版GTFSから除く。
/// 両端が該当する便だけを除き、同じ route_id に残っている別区間の便は保持する。
fn exclude_retired_nishi_tokyo_oku12(data: &mut GtfsData) {
    let prefix = format!("{}:", feed::NISHI_TOKYO_BUS.id);
    let candidates: HashSet<_> = data
        .routes
        .iter()
        .filter(|route| {
            route.route_id.starts_with(&prefix)
                && route
                    .route_short_name
                    .as_deref()
                    .or(route.route_long_name.as_deref())
                    == Some("奥12")
        })
        .map(|route| route.route_id.as_str())
        .collect();
    if candidates.is_empty() {
        return;
    }

    let mut endpoints: HashMap<_, (Option<&model::StopTime>, Option<&model::StopTime>)> = data
        .trips
        .iter()
        .filter(|trip| candidates.contains(trip.route_id.as_str()))
        .map(|trip| (trip.trip_id.as_str(), (None, None)))
        .collect();
    for time in &data.stop_times {
        if let Some((first, last)) = endpoints.get_mut(time.trip_id.as_str()) {
            if first.is_none_or(|stop| time.stop_sequence < stop.stop_sequence) {
                *first = Some(time);
            }
            if last.is_none_or(|stop| time.stop_sequence > stop.stop_sequence) {
                *last = Some(time);
            }
        }
    }

    let stop_names: HashMap<_, _> = data
        .stops
        .iter()
        .map(|stop| (stop.stop_id.as_str(), stop.stop_name.as_str()))
        .collect();
    let terminal_name = |time: Option<&model::StopTime>| {
        time.and_then(|stop| stop_names.get(stop.stop_id.as_str()).copied())
    };
    let excluded: HashSet<_> = endpoints
        .into_iter()
        .filter(|(_, (first, last))| {
            matches!(
                (terminal_name(*first), terminal_name(*last)),
                (Some("奥多摩駅"), Some("小菅の湯")) | (Some("小菅の湯"), Some("奥多摩駅"))
            )
        })
        .map(|(trip_id, _)| trip_id.to_owned())
        .collect();
    if !excluded.is_empty() {
        crate::info!("廃止済みの西東京バス奥12を {} 便除外した", excluded.len());
    }
    data.exclude_trips(&excluded);
}

/// 全フィードを取得して読み込む。
///
/// 1 つのフィードが落ちても他は取り込む。事業者側の一時的な不調や URL 変更で
/// バスが丸ごと消えるのは影響が大きすぎるため、警告にとどめて先へ進む。
pub fn load(companies: &mut crate::table::Table) -> Result<GtfsData> {
    let mut data = GtfsData::default();

    for feed in feed::GTFS_FEEDS {
        load_gtfs_feed(&mut data, feed);
    }

    match odpt::download() {
        Ok(odpt_data) => odpt::load(&mut data, &odpt_data),
        Err(e) => warn!("東急バスの ODPT JSON を取得できない: {e}。このフィードを飛ばす"),
    }

    // 既存の路線・停留所 ID の衝突解決順を維持するため、東急の後に足す。
    load_gtfs_feed(&mut data, &feed::NAGOYA_CITY_BUS);
    load_gtfs_feed(&mut data, &feed::HOKKAIDO_CHUO_BUS);
    load_gtfs_feed(&mut data, &feed::HOKKAIDO_EXPRESS_BUS);
    load_gtfs_feed(&mut data, &feed::JOTETSU_BUS);
    load_gtfs_feed(&mut data, &feed::CHIYODA_KAZAGURUMA);
    load_gtfs_feed(&mut data, &feed::ODAKYU_BUS);
    load_gtfs_feed(&mut data, &feed::NISHI_TOKYO_BUS);
    exclude_retired_nishi_tokyo_oku12(&mut data);
    if let Some(chiibus) = read_complete_feed(&feed::MINATO_CHIIBUS, |_| {}) {
        data.append_feed(chiibus);
    }

    load_gtfs_feed(&mut data, &feed::BUNKYO_BGURU);
    registered::load(&mut data, companies)?;
    data.drop_dangling_parents();

    // 1 つも取り込めていない場合は失敗させる。ここで成功にすると、バスが
    // 丸ごと欠けた generated/*.csv がビルド成功として出てしまう。
    // 鉄道だけで良い場合は DISABLE_BUS_FEATURE=true を使う。
    if data.routes.is_empty() {
        bail!(
            "GTFS のフィードを 1 つも取り込めなかった。\
             ODPT_ACCESS_TOKEN を設定するか、バスが不要なら DISABLE_BUS_FEATURE=true を指定する"
        );
    }

    crate::info!(
        "GTFS 取り込み: 系統 {} / 停留所 {} / 便 {} / 停車 {}",
        data.routes.len(),
        data.stops.len(),
        data.trips.len(),
        data.stop_times.len()
    );
    Ok(data)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn retired_nishi_tokyo_oku12_excludes_only_the_old_direct_route() {
        let dir = tempfile::tempdir().unwrap();
        let feed = GtfsFeed {
            path: dir.path().to_str().unwrap(),
            ..feed::NISHI_TOKYO_BUS
        };
        fs::write(
            dir.path().join("routes.txt"),
            "route_id,route_short_name,route_type\nold,奥12,3\nnew,奥12,3\nmixed,奥12,3\nother,奥09,3\nunused,奥10,3\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("stops.txt"),
            "stop_id,stop_name,stop_lat,stop_lon\na,奥多摩駅,35.0,139.0\nb,大津久,35.1,139.0\nc,小菅の湯,35.2,139.0\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("trips.txt"),
            "route_id,trip_id\nold,out\nold,back\nnew,short\nmixed,mixed_old\nmixed,mixed_short\nother,local\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("stop_times.txt"),
            "trip_id,stop_id,stop_sequence\nout,c,3\nout,a,1\nout,b,2\nback,c,1\nback,a,2\nshort,a,1\nshort,b,2\nmixed_old,a,1\nmixed_old,c,2\nmixed_short,a,1\nmixed_short,b,2\nlocal,a,1\nlocal,b,2\n",
        )
        .unwrap();

        let mut data = GtfsData::default();
        parse::load_feed(&mut data, &feed, true).unwrap();
        let village = GtfsFeed {
            id: "test_village",
            ..feed
        };
        parse::load_feed(&mut data, &village, true).unwrap();

        exclude_retired_nishi_tokyo_oku12(&mut data);
        exclude_retired_nishi_tokyo_oku12(&mut data);
        assert!(!data.has_trip(&feed::scoped_id(&feed, "out")));
        assert!(!data.has_trip(&feed::scoped_id(&feed, "back")));
        assert!(!data.has_trip(&feed::scoped_id(&feed, "mixed_old")));
        assert!(data.has_trip(&feed::scoped_id(&feed, "mixed_short")));
        assert!(!data.has_stop(&feed::scoped_id(&feed, "c")));
        assert!(data.has_stop(&feed::scoped_id(&feed, "b")));
        assert!(data.has_trip(&feed::scoped_id(&feed, "short")));
        assert!(data.has_trip(&feed::scoped_id(&feed, "local")));
        assert!(data.has_trip(&feed::scoped_id(&village, "out")));
        assert!(data.has_stop(&feed::scoped_id(&village, "c")));
        assert!(!data
            .routes
            .iter()
            .any(|route| route.route_id == feed::scoped_id(&feed, "old")));
        for kept in ["mixed", "unused"] {
            assert!(data
                .routes
                .iter()
                .any(|route| route.route_id == feed::scoped_id(&feed, kept)));
        }
        assert_eq!(data.routes.len(), 9);
        assert_eq!(data.stop_times.len(), 19);
    }

    #[test]
    fn complete_feed_rejects_invalid_stop_times() {
        let dir =
            std::env::temp_dir().join(format!("stationapi_pp_strict_gtfs_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("routes.txt"),
            "route_id,route_long_name,route_type\nr,テスト,3\n",
        )
        .unwrap();
        fs::write(
            dir.join("stops.txt"),
            "stop_id,stop_name,stop_lat,stop_lon\ns,停留所,35.0,139.0\n",
        )
        .unwrap();
        fs::write(dir.join("trips.txt"), "route_id,trip_id\nr,t\n").unwrap();
        let feed = GtfsFeed {
            path: dir.to_str().unwrap(),
            ..feed::MINATO_CHIIBUS
        };
        let stop_times = dir.join("stop_times.txt");
        let valid = "trip_id,stop_id,stop_sequence\nt,s,1\n";
        fs::write(&stop_times, valid).unwrap();
        let accepts_valid = read_complete_feed(&feed, |_| {}).is_some();
        fs::write(&stop_times, format!("{valid}unknown,s,2\n")).unwrap();
        let rejects_unknown_trip = read_complete_feed(&feed, |_| {}).is_none();
        fs::write(&stop_times, format!("{valid}t,unknown,2\n")).unwrap();
        let rejects_unknown_stop = read_complete_feed(&feed, |_| {}).is_none();
        fs::write(&stop_times, format!("{valid}t,s,1\n")).unwrap();
        let rejects_duplicate_sequence = read_complete_feed(&feed, |_| {}).is_none();
        fs::write(&stop_times, "trip_id,stop_id,stop_sequence\nt,s,invalid\n").unwrap();
        let rejects_invalid_sequence = read_complete_feed(&feed, |_| {}).is_none();
        fs::write(&stop_times, "trip_id,stop_id,stop_sequence\nt,s,-1\n").unwrap();
        let rejects_negative_sequence = read_complete_feed(&feed, |_| {}).is_none();
        fs::write(&stop_times, valid).unwrap();
        fs::write(
            dir.join("routes.txt"),
            "route_id,route_long_name,route_type\nr,テスト,3\nseasonal,季節路線,3\n",
        )
        .unwrap();
        let rejects_unused_route_by_default = read_complete_feed(&feed, |_| {}).is_none();
        let skips_unused_route_when_allowed =
            read_complete_feed(&feed, GtfsData::drop_routes_without_trips)
                .is_some_and(|data| data.routes.len() == 1);
        fs::write(dir.join("trips.txt"), "route_id,trip_id\nr,t\nseasonal,u\n").unwrap();
        let rejects_route_with_trip_but_no_stop_times =
            read_complete_feed(&feed, GtfsData::drop_routes_without_trips).is_none();
        fs::write(dir.join("trips.txt"), "route_id,trip_id\nr,t\n").unwrap();
        fs::write(
            dir.join("routes.txt"),
            "route_id,route_long_name,route_type\nr,テスト,3\npaused,運休中,3\nwithdrawn,廃止,3\n",
        )
        .unwrap();
        fs::write(
            dir.join("stops.txt"),
            "stop_id,stop_name,stop_lat,stop_lon,parent_station\ns,乗り場,35.0,139.0,p\np,親停留所,35.0,139.0,\nu,未使用,36.0,139.0,\nx,廃止停留所,36.0,139.0,\n",
        )
        .unwrap();
        fs::write(
            dir.join("trips.txt"),
            "route_id,trip_id\nr,t\nwithdrawn,w\n",
        )
        .unwrap();
        fs::write(&stop_times, format!("{valid}w,x,1\n")).unwrap();
        let accepts_exclusion_before_validation = read_complete_feed(&feed, |data| {
            data.exclude_routes(&HashSet::from([
                feed::scoped_id(&feed, "paused"),
                feed::scoped_id(&feed, "withdrawn"),
            ]));
        })
        .is_some_and(|data| {
            data.routes.len() == 1
                && data.has_stop(&feed::scoped_id(&feed, "s"))
                && data.has_stop(&feed::scoped_id(&feed, "p"))
                && data.has_stop(&feed::scoped_id(&feed, "u"))
                && !data.has_stop(&feed::scoped_id(&feed, "x"))
        });
        fs::remove_dir_all(dir).unwrap();
        assert!(
            accepts_valid
                && rejects_unknown_trip
                && rejects_unknown_stop
                && rejects_duplicate_sequence
                && rejects_invalid_sequence
                && rejects_negative_sequence
                && rejects_unused_route_by_default
                && skips_unused_route_when_allowed
                && rejects_route_with_trip_but_no_stop_times
                && accepts_exclusion_before_validation
        );
    }
}
