//! フィード別の設定を読み込み、既存フィードの後に追加する。

use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;

use super::{feed, model::GtfsData, read_complete_feed_prepared};
use crate::table::{int, text, Table};

#[path = "normalization.rs"]
mod normalization;
use normalization::Normalization;

const NAMESPACE_PREFIX: &str = "zz_gtfs_";
const ODPT_AUTH_PREFIX: &str = "https://api.odpt.org/";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    name: String,
    url: String,
    source: String,
    ptd_hs: Option<PtdHsEdition>,
    license: String,
    #[serde(default)]
    bundled_archive: bool,
    #[serde(default)]
    excluded_route_ids: Vec<String>,
    #[serde(default)]
    stop_prefecture_fallbacks: BTreeMap<String, i32>,
    company_cd: Option<i32>,
    company: Option<Company>,
    #[serde(default)]
    agencies: BTreeMap<String, Agency>,
    #[serde(default)]
    allow_routes_without_trips: bool,
    #[serde(default)]
    normalization: Option<Normalization>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PtdHsEdition {
    agency_id: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Agency {
    company_cd: i32,
    company: Option<Company>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Company {
    name: String,
    name_full: Option<String>,
    kana: String,
    english: String,
    url: String,
}

/// 設定ファイルから登録した名前空間を識別する。
pub(super) fn is_registered(id: &str) -> bool {
    id.starts_with(NAMESPACE_PREFIX)
}

/// 既存の採番を保つため、設定ファイルを名前順に適用する。
pub(super) fn load(data: &mut GtfsData, companies: &mut Table) -> Result<()> {
    let mut paths = fs::read_dir("data/gtfs-feeds")?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
    paths.sort();
    // 展開先は登録名ごとに独立している。事業者と路線は完了順に追加しない。
    for batch in paths.chunks(4) {
        std::thread::scope(|scope| -> Result<()> {
            let downloads: Vec<_> = batch
                .iter()
                .map(|path| {
                    scope.spawn(move || {
                        let registration = RegisteredFeed::read(path)?;
                        let downloaded = registration.download();
                        Ok::<_, anyhow::Error>((registration, downloaded))
                    })
                })
                .collect();
            for (path, download) in batch.iter().zip(downloads) {
                download
                    .join()
                    .expect("GTFS download thread panicked")
                    .and_then(|(registration, downloaded)| {
                        load_registration(data, companies, &registration, downloaded)
                    })
                    .with_context(|| format!("GTFS 設定 {}", path.display()))?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn validate_prefecture_fallbacks(id: &str, fallbacks: &BTreeMap<String, i32>) -> Result<()> {
    ensure!(
        fallbacks.is_empty() || super::prefecture::uses_coordinates(id),
        "{id} は座標判定対象外のため停留所の都道府県補完を設定できません"
    );
    for (stop_id, code) in fallbacks {
        ensure!(
            (1..=47).contains(code),
            "停留所 {stop_id} の都道府県コード {code} が不正"
        );
    }
    Ok(())
}

struct RegisteredFeed<'a> {
    id: &'a str,
    cache: String,
    registration: Registration,
}

impl<'a> RegisteredFeed<'a> {
    fn read(path: &'a Path) -> Result<Self> {
        let id = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        ensure!(
            is_registered(id)
                && id.len() > NAMESPACE_PREFIX.len()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "ファイル名は zz_gtfs_ に続く英小文字・数字・アンダースコアを使う"
        );
        let registration: Registration = serde_json::from_reader(fs::File::open(path)?)?;
        let valid_url = |url: &str| {
            url.starts_with("https://")
                || (registration.bundled_archive && url.starts_with("http://"))
        };
        ensure!(
            valid_url(&registration.url)
                && valid_url(&registration.source)
                && !registration.license.trim().is_empty(),
            "配布先・出典・ライセンスが必要（ネットワーク取得はHTTPSのみ）"
        );
        validate_prefecture_fallbacks(id, &registration.stop_prefecture_fallbacks)?;
        let mut cache = format!("data/gtfs-cache/{id}");
        ensure!(
            (registration.url == feed::PTD_HS_URL) == registration.ptd_hs.is_some(),
            "PTD-HS の配布先には事業者 ID と版を指定してください"
        );
        if let Some(edition) = &registration.ptd_hs {
            ensure!(
                edition
                    .agency_id
                    .split('_')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                    && edition.version.len() == 14
                    && edition.version.bytes().all(|b| b.is_ascii_digit()),
                "PTD-HS の配布先・事業者 ID・版が不正"
            );
            cache = format!("{cache}/{}-{}", edition.agency_id, edition.version);
        }
        Ok(Self {
            id,
            cache,
            registration,
        })
    }

    fn download(&self) -> Result<()> {
        if self.registration.bundled_archive {
            return Ok(());
        }
        let feed = self.feed();
        match &self.registration.ptd_hs {
            Some(edition) => feed::download_ptd_hs(&feed, &edition.agency_id, &edition.version),
            None => feed::download(&feed),
        }
    }

    fn feed(&self) -> feed::GtfsFeed<'_> {
        feed::GtfsFeed {
            id: self.id,
            name: &self.registration.name,
            path: &self.cache,
            url: &self.registration.url,
            requires_consumer_key: self.registration.url.starts_with(ODPT_AUTH_PREFIX),
        }
    }
}

/// 2027-04-01 廃止の山交バス天童～北町線「老野森三丁目」を旧版GTFSから除く。
/// 他系統・他フィードの同名停留所には適用しない。配布元で削除済みなら何もしない。
fn exclude_retired_yamako_stop(feed: &feed::GtfsFeed, data: &mut GtfsData) {
    if feed.id != "zz_gtfs_0828_yamagata_0115" {
        return;
    }
    let routes = [
        "R060100057000000",
        "R060100057010000",
        "R060100057020000",
        "R060100057030000",
    ]
    .map(|id| feed::scoped_id(feed, id))
    .into_iter()
    .collect();
    let stops = ["S060100072900100", "S060100072900200"]
        .map(|id| feed::scoped_id(feed, id))
        .into_iter()
        .collect();
    data.exclude_route_stops(&routes, &stops);
}

fn load_registration(
    data: &mut GtfsData,
    companies: &mut Table,
    registered: &RegisteredFeed,
    downloaded: Result<()>,
) -> Result<()> {
    let registration = &registered.registration;
    let temporary = registration
        .bundled_archive
        .then(tempfile::tempdir)
        .transpose()?;
    let mut feed = registered.feed();
    if let Some(directory) = &temporary {
        feed.path = directory
            .path()
            .to_str()
            .context("GTFS 展開先が UTF-8 ではない")?;
    }
    let Some(mut feed_data) = read_complete_feed_prepared(
        &feed,
        || {
            downloaded?;
            if registration.bundled_archive {
                let archive =
                    Path::new("data/gtfs-archives").join(format!("{}.zip", registered.id));
                let file = fs::File::open(&archive)
                    .with_context(|| format!("同梱原本 {}", archive.display()))?;
                feed::extract_archive(file, Path::new(feed.path))?;
            }
            registration
                .normalization
                .map_or(Ok(()), |profile| profile.prepare(Path::new(feed.path)))
        },
        |data| {
            if !registration.excluded_route_ids.is_empty() {
                let excluded = registration
                    .excluded_route_ids
                    .iter()
                    .map(|route_id| feed::scoped_id(&feed, route_id))
                    .collect();
                data.exclude_routes(&excluded);
            }
            exclude_retired_yamako_stop(&feed, data);
            if registration.allow_routes_without_trips {
                data.drop_routes_without_trips();
            } else if feed.id == "zz_gtfs_0634_okayama_0616" {
                // 中鉄バスの12月25日・26日版で便のない路線だけを対象とする。同名の別日付や復旧した便は残す。
                const EMPTY_ROUTES: [&str; 7] = [
                    "4_101_20261228",
                    "4_101_20261229",
                    "4_101_20261231",
                    "4_304_20261228",
                    "4_304_20261229",
                    "4_304_20261231",
                    "4_703_20261231",
                ];
                data.drop_routes_without_trips_if(|id| {
                    id.split_once(':')
                        .is_some_and(|(_, route)| EMPTY_ROUTES.contains(&route))
                });
            }
        },
    ) else {
        return Ok(());
    };
    for (stop_id, code) in &registration.stop_prefecture_fallbacks {
        let scoped_id = feed::scoped_id(&feed, stop_id);
        if let Some(stop) = feed_data
            .stops
            .iter_mut()
            .find(|stop| stop.stop_id == scoped_id)
        {
            stop.prefecture_fallback = Some(*code);
        }
    }
    if let Some(code) = registration.company_cd {
        ensure!(
            registration.agencies.is_empty(),
            "単一事業者と複数事業者の設定が重複"
        );
        register_company(companies, code, registration.company.as_ref())?;
        for route in &mut feed_data.routes {
            route.company_cd = Some(code);
        }
    } else {
        ensure!(
            registration.company.is_none() && !registration.agencies.is_empty(),
            "路線別の事業者設定が必要"
        );
        for route in &mut feed_data.routes {
            let agency_id = route.agency_id.as_deref().unwrap_or_default();
            let agency = registration.agencies.get(agency_id).with_context(|| {
                format!(
                    "路線 {} の agency_id {agency_id:?} が未登録",
                    route.route_id
                )
            })?;
            route.company_cd = Some(agency.company_cd);
        }
        for agency in registration.agencies.values() {
            register_company(companies, agency.company_cd, agency.company.as_ref())?;
        }
    }
    data.append_feed(feed_data);
    crate::info!("{} の GTFS を取り込んだ", feed.name);
    Ok(())
}

#[cfg(test)]
#[path = "daito_tests.rs"]
mod daito_tests;

/// 既存の事業者を再利用し、同じコードで異なる事業者を登録する誤りを防ぐ。
fn register_company(table: &mut Table, code: i32, company: Option<&Company>) -> Result<()> {
    let code_cell = int(code);
    let code_col = table.col("company_cd");
    let existing = table.rows().iter().find(|row| row[code_col] == code_cell);
    let Some(company) = company else {
        ensure!(existing.is_some(), "事業者コード {code} が未登録");
        return Ok(());
    };
    let row = vec![
        code_cell,
        int(99),
        text(&company.name),
        text(&company.kana),
        text(company.name_full.as_deref().unwrap_or(&company.name)),
        text(&company.name),
        text(&company.english),
        text(&company.english),
        text(&company.url),
        int(0),
        int(0),
        int(code),
    ];
    if let Some(existing) = existing {
        ensure!(*existing == row, "事業者コード {code} が異なる事業者と重複");
    } else {
        table.push(row);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn import_fixture(id: &str, routes: &str, trips: &str, times: &str) -> GtfsData {
        let dir = tempfile::tempdir().unwrap();
        for (file, header, rows) in [
            ("routes", "route_id,route_long_name,route_type", routes),
            ("trips", "route_id,trip_id", trips),
            (
                "stops",
                "stop_id,stop_name,stop_lat,stop_lon",
                "s,停留所,35,139\n",
            ),
            ("stop_times", "trip_id,stop_id,stop_sequence", times),
        ] {
            fs::write(
                dir.path().join(format!("{file}.txt")),
                format!("{header}\n{rows}"),
            )
            .unwrap();
        }
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../data/gtfs-feeds/{id}.json"));
        let mut registered = RegisteredFeed::read(&path).unwrap();
        registered.cache = dir.path().to_str().unwrap().to_owned();
        let mut data = GtfsData::default();
        let mut companies = if registered.registration.company.is_none() {
            crate::rail::Dataset::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../data"))
                .unwrap()
                .companies
        } else {
            Table::new(crate::rail::COMPANY_COLUMNS, Some("company_cd"))
        };
        load_registration(&mut data, &mut companies, &registered, Ok(())).unwrap();
        data
    }

    #[test]
    fn chutetsu_accepts_only_known_empty_routes_until_trips_return() {
        let id = "zz_gtfs_0634_okayama_0616";
        let routes = "r,５３号線,3\n\
                      4_101_20261228,５３号線,3\n\
                      4_101_20261229,５３号線,3\n\
                      4_101_20261231,５３号線,3\n\
                      4_304_20261228,岡山神戸,3\n\
                      4_304_20261229,岡山神戸,3\n\
                      4_703_20261231,岡山⇔真庭方面,3\n";
        let trips = "r,t\n";
        let times = "t,s,1\n";
        let data = import_fixture(id, routes, trips, times);
        assert_eq!(data.routes.len(), 1);
        assert_eq!(data.routes[0].route_id, format!("{id}:r"));
        assert_eq!(data.routes[0].company_cd, Some(1219));

        // 12月26日版では真庭方面の便が戻り、岡山神戸の便がなくなった。
        let updated = format!("{routes}4_304_20261231,岡山神戸,3\n");
        let trips_26 = "r,t\n4_703_20261231,u\n";
        let data = import_fixture(id, &updated, trips_26, "t,s,1\nu,s,1\n");
        assert_eq!(data.routes.len(), 2);
        assert_eq!(data.routes[1].route_id, format!("{id}:4_703_20261231"));

        let restored = "r,t\n4_101_20261228,u\n";
        assert!(import_fixture(id, routes, restored, times)
            .routes
            .is_empty());
        let data = import_fixture(id, routes, restored, "t,s,1\nu,s,1\n");
        assert_eq!(data.routes.len(), 2);
        assert_eq!(data.stop_times.len(), 2);
        let unknown = "r,５３号線,3\n4_101_20261230,５３号線,3\n";
        assert!(import_fixture(id, unknown, trips, times).routes.is_empty());
    }

    #[test]
    fn okaden_only_skips_known_times_until_the_trip_returns() {
        let id = "zz_gtfs_0635_okayama_0617";
        let routes = "r,大学病院線,3\n";
        let trips = "r,t\n";
        let times = "t,s,1\n1191_1104416_20261231,s,1\n";
        let data = import_fixture(id, routes, trips, times);
        assert_eq!(data.stop_times.len(), 1);
        assert_eq!(data.stop_times[0].trip_id, format!("{id}:t"));

        let restored = "r,t\nr,1191_1104416_20261231\n";
        let data = import_fixture(id, routes, restored, times);
        assert_eq!(data.stop_times.len(), 2);
        assert_eq!(
            data.stop_times[1].trip_id,
            format!("{id}:1191_1104416_20261231")
        );
        for invalid in [
            "1191_1104417_20261231,s,1",
            "1191_1104416_20261231,unknown,1",
            "1191_1104416_20261231,s,-1",
        ] {
            assert!(
                import_fixture(id, routes, trips, &format!("t,s,1\n{invalid}\n"))
                    .routes
                    .is_empty()
            );
        }
        assert!(
            import_fixture("zz_gtfs_0692_kumamoto_0770", routes, trips, times)
                .routes
                .is_empty()
        );
    }

    #[test]
    fn sanko_checks_known_stop_times_again_when_the_trip_returns() {
        let id = "zz_gtfs_0692_kumamoto_0770";
        let routes = "r,戸次上村→→曲手,3\n";
        let trips = "r,t\n";
        let times = "t,s,1\n\
                     728801_9524_20261231,s,1\n\
                     728801_9524_20261231,6820_0,14\n\
                     728802_11955_20261231,s,1\n\
                     728803_14374_20261231,s,1\n\
                     728804_16804_20261231,s,1\n\
                     728805_19235_20261231,s,1\n";
        let data = import_fixture(id, routes, trips, times);
        assert_eq!(data.stop_times.len(), 1);
        assert_eq!(data.stop_times[0].trip_id, format!("{id}:t"));
        assert_eq!(data.routes[0].company_cd, Some(1265));

        let restored = "r,t\nr,728801_9524_20261231\n";
        let bad_route = "r,t\nunknown,728801_9524_20261231\n";
        assert!(import_fixture(id, routes, bad_route, times)
            .routes
            .is_empty());
        assert!(import_fixture(id, routes, restored, times)
            .routes
            .is_empty());
        let data = import_fixture(id, routes, restored, "t,s,1\n728801_9524_20261231,s,1\n");
        assert_eq!(data.trips.len(), 2);
        assert_eq!(data.stop_times.len(), 2);
        assert!(
            import_fixture(id, routes, trips, "t,s,1\n728801_9524_20261231,s,-1\n")
                .routes
                .is_empty()
        );
        assert!(
            import_fixture(id, routes, trips, "t,s,1\n728801_9525_20261231,s,1\n")
                .routes
                .is_empty()
        );
        assert!(
            import_fixture("zz_gtfs_0634_okayama_0616", routes, trips, times)
                .routes
                .is_empty()
        );
    }

    #[test]
    fn retired_yamako_stop_preserves_other_routes_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let feed = feed::GtfsFeed {
            id: "zz_gtfs_0828_yamagata_0115",
            name: "山交バス",
            path: dir.path().to_str().unwrap(),
            url: "https://example.com/feed.zip",
            requires_consumer_key: false,
        };
        fs::write(
            dir.path().join("routes.txt"),
            "route_id,route_long_name,route_type\nR060100057000000,天童～北町線,3\nR060100057010000,天童～北町線,3\nR060100057020000,天童～北町線,3\nR060100057030000,天童～北町線,3\nother,別路線,3\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("stops.txt"),
            "stop_id,stop_name,stop_lat,stop_lon\na,前停留所,38.1,140.1\nS060100072900100,老野森三丁目,38.2,140.2\nS060100072900200,老野森三丁目,38.2,140.3\nb,後停留所,38.3,140.3\n",
        )
        .unwrap();
        let mut trips = String::from("route_id,trip_id\n");
        let mut times = String::from("trip_id,stop_id,stop_sequence\n");
        for (index, route) in [
            "R060100057000000",
            "R060100057010000",
            "R060100057020000",
            "R060100057030000",
            "other",
        ]
        .iter()
        .enumerate()
        {
            trips.push_str(&format!("{route},t{index}\n"));
            let (first, middle, last) = if index < 2 || index == 4 {
                ("a", "S060100072900100", "b")
            } else {
                ("b", "S060100072900200", "a")
            };
            times.push_str(&format!(
                "t{index},{first},1\nt{index},{middle},2\nt{index},{last},3\n"
            ));
        }
        fs::write(dir.path().join("trips.txt"), trips).unwrap();
        fs::write(dir.path().join("stop_times.txt"), times).unwrap();

        let mut data = GtfsData::default();
        crate::gtfs::parse::load_feed(&mut data, &feed, true).unwrap();
        let other_feed = feed::GtfsFeed {
            id: "other_feed",
            ..feed
        };
        crate::gtfs::parse::load_feed(&mut data, &other_feed, true).unwrap();
        exclude_retired_yamako_stop(&other_feed, &mut data);
        assert_eq!(data.stop_times.len(), 30);
        exclude_retired_yamako_stop(&feed, &mut data);
        exclude_retired_yamako_stop(&feed, &mut data);
        assert_eq!(data.stop_times.len(), 26);
        assert_eq!(data.routes.len(), 10);
        assert_eq!(data.trips.len(), 10);
        crate::gtfs::verify_patterns(&data).unwrap();
        let mapping = crate::gtfs::integrate::build_stop_route_mapping(&data);
        let first_stop = feed::scoped_id(&feed, "S060100072900100");
        let second_stop = feed::scoped_id(&feed, "S060100072900200");
        assert_eq!(mapping[&first_stop].len(), 1);
        assert_eq!(mapping[&first_stop][0].0, feed::scoped_id(&feed, "other"));
        assert!(!mapping.contains_key(&second_stop));
        assert!(mapping.contains_key(&feed::scoped_id(&other_feed, "S060100072900200")));
        let grouped = data.stop_times_by_trip();
        for index in 0..4 {
            let id = feed::scoped_id(&feed, &format!("t{index}"));
            let times = &grouped[id.as_str()];
            assert_eq!(times.len(), 2);
            assert_eq!(times[0].stop_sequence, 1);
            assert_eq!(times[1].stop_sequence, 3);
        }
    }

    #[test]
    fn registered_company_definitions_are_consistent() {
        let data_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../data");
        let mut companies = crate::rail::Dataset::load(&data_dir).unwrap().companies;
        let mut paths: Vec<_> = fs::read_dir(data_dir.join("gtfs-feeds"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort();
        for path in paths {
            let entry = RegisteredFeed::read(&path).unwrap();
            let registration = entry.registration;
            let mut check = |code, company: Option<&Company>| {
                register_company(&mut companies, code, company)
                    .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            };
            if let (Some(code), Some(company)) = (registration.company_cd, &registration.company) {
                check(code, Some(company));
            }
            for agency in registration.agencies.values() {
                check(agency.company_cd, agency.company.as_ref());
            }
        }
    }

    #[test]
    fn prefecture_fallbacks_require_a_coordinate_feed_and_valid_code() {
        let ako = "zz_gtfs_0362_hyogo_0560";
        let tokyo = "zz_gtfs_0237_chuo_edobus";
        let mut poles = BTreeMap::new();
        assert!(validate_prefecture_fallbacks(tokyo, &poles).is_ok());
        poles.insert("92_0".to_string(), 28);
        assert!(validate_prefecture_fallbacks(ako, &poles).is_ok());
        assert!(validate_prefecture_fallbacks(tokyo, &poles).is_err());
        poles.insert("92_0".to_string(), 48);
        assert!(validate_prefecture_fallbacks(ako, &poles).is_err());
    }

    #[test]
    fn company_full_name_is_optional_and_keeps_the_short_name() {
        let mut table = Table::new(crate::rail::COMPANY_COLUMNS, Some("company_cd"));
        let mut registration: Registration = serde_json::from_value(serde_json::json!({
            "name": "テストフィード",
            "url": "https://example.com/feed.zip",
            "source": "https://example.com/",
            "license": "CC0",
            "company_cd": 1,
            "company": {
                "name": "テストバス",
                "kana": "テストバス",
                "english": "Test Bus",
                "url": "https://example.com/"
            }
        }))
        .unwrap();
        register_company(
            &mut table,
            registration.company_cd.unwrap(),
            registration.company.as_ref(),
        )
        .unwrap();

        registration.company_cd = Some(2);
        registration.company.as_mut().unwrap().name_full = Some("テストバス株式会社".into());
        register_company(
            &mut table,
            registration.company_cd.unwrap(),
            registration.company.as_ref(),
        )
        .unwrap();

        let full = table.col("company_name_h");
        let short = table.col("company_name_r");
        assert_eq!(table.rows()[0][full].as_deref(), Some("テストバス"));
        assert_eq!(table.rows()[1][full].as_deref(), Some("テストバス株式会社"));
        assert_eq!(table.rows()[1][short].as_deref(), Some("テストバス"));
    }
}

#[cfg(test)]
mod limonbus_tests {
    use super::*;

    #[test]
    fn limonbus_preserves_routes_patterns_platforms_and_prefectures() {
        let registration: Registration = serde_json::from_str(include_str!(
            "../../../data/gtfs-feeds/zz_gtfs_0262_osaka_0535_limonbus.json"
        ))
        .unwrap();
        let feed = feed::GtfsFeed {
            id: "zz_gtfs_0262_osaka_0535_limonbus",
            name: &registration.name,
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/test_data/limonbus"),
            url: &registration.url,
            requires_consumer_key: false,
        };
        let mut gtfs = GtfsData::default();
        crate::gtfs::parse::load_feed(&mut gtfs, &feed, true).unwrap();
        crate::gtfs::verify_patterns(&gtfs).unwrap();
        assert_eq!(gtfs.routes.len(), 4);
        assert_eq!(gtfs.stops.len(), 11);
        assert_eq!(gtfs.trips.len(), 4);
        for route in &mut gtfs.routes {
            route.company_cd = registration.company_cd;
        }
        let mut dataset =
            crate::rail::Dataset::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../data"))
                .unwrap();
        register_company(
            &mut dataset.companies,
            registration.company_cd.unwrap(),
            registration.company.as_ref(),
        )
        .unwrap();
        let lines = dataset.lines.len();
        let stations = dataset.stations.len();
        let types = dataset.types.len();
        let sst = dataset.sst.len();
        crate::gtfs::integrate::integrate(&mut dataset, &gtfs).unwrap();
        assert_eq!(dataset.lines.len() - lines, 4);
        assert_eq!(dataset.types.len() - types, 4);
        assert_eq!(dataset.stations.len() - stations, 24);
        assert_eq!(dataset.sst.len() - sst, 24);
        let name = dataset.stations.col("station_name");
        let prefecture = dataset.stations.col("pref_cd");
        let platform = dataset.stations.col("platform_code");
        let expected = [
            ("大阪・なんば", "27"),
            ("京都駅", "26"),
            ("金沢駅", "17"),
            ("高山駅", "21"),
            ("ひだホテルプラザ", "21"),
            ("平湯", "21"),
            ("河口湖駅", "19"),
            ("ハイランドリゾートホテル＆スパ", "19"),
            ("東京八重洲", "13"),
            ("松本", "20"),
        ];
        for (stop, code) in expected {
            let rows: Vec<_> = dataset.stations.rows()[stations..]
                .iter()
                .filter(|row| row[name].as_deref() == Some(stop))
                .collect();
            assert!(!rows.is_empty(), "missing {stop}");
            assert!(
                rows.iter()
                    .all(|row| row[prefecture].as_deref() == Some(code)),
                "wrong prefecture for {stop}"
            );
            if stop == "大阪・なんば" {
                assert!(rows.iter().all(|row| row[platform].as_deref() == Some("5")));
            }
        }
    }
}
