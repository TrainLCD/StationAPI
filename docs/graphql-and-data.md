# GraphQL queries and data processing

Use these rules with the [repository guidelines](../AGENTS.md#graphql-クエリの概要). Paths below are relative to the repository root.

## GraphQL field selection

Each root field gets its own projection. Use the selected child fields when converting nested DTOs or adding presentation-only data. Keep lookups and validation that determine row membership, order, or a requested calculation even when their intermediate values are not returned. Non-GraphQL callers default to all fields. Compare a projected query with full enrichment when changing dependencies.

## Station name search ranking

`index::search_by_name` ranks exact matches before prefixes before substrings, taking the best match across the existing name/readings/translations. Rank is computed once per candidate; ties use station group ID, name, and station ID. Apply reachability filtering before the result limit, preserving this order.

## Stations

`station`, `stations`, `stationGroupStations`, `stationsNearby`, `lineStations`, `stationsByName`, `lineGroupStations`, `lineListStations`, `lineGroupListStations`. `QueryInteractor` enriches stations with lines, companies, station numbers, and train types.

`lineStations` resolves the line's local train-type group (rail `kind` 0/1 or a `priority > 0` type; a bullet-train line, which has no local service, takes the group of its stopping train type with the smallest `types.id`, e.g. Nozomi or Hayabusa) and returns its stops carrying that group's train type, with or without `stationId`, so a client that never picked a train type still has the `lineGroupId` `trainRoute` requires; when no such group exists — bus lines only carry `BusRoute` (`kind` 7, `priority` 0) variants — it falls back to the line's plain typeless station list so bus stop listings never return empty.

`stationsByName` with `fromStationGroupId` returns the stations reachable from there: stations sharing a line group with the origin (`line_group_cd` set, `has_train_types` true), same-line stations when either side has no line group, and — for rail — stations reachable by transferring, i.e. those for which `connectedRoutes` with `viaLineId` set to the station's line returns a route (`line_group_cd` empty, `has_train_types` false).

The transfer check uses `RouteTopology` (`stationapi/src/domain/route_topology.rs`), a time-free copy of the `connectedRoutes` network built straight from the index without `Station` entities or time estimates (about 20 ms instead of about 190 ms, cached in its own `OnceLock`); `RouteNetwork` holds the same topology, both share `trim_pattern` and `line_group_rows`, and a real-data test asserts the two are equal. A ride-limited BFS identifies candidate stations. To prevent a transfer at the destination itself, we check cut vertices in bidirectional components and every candidate in components containing a one-way service. If every stop at that station group is on the requested line, the first arrival already qualifies. Otherwise we repeat the search without transferring at the destination.

## Lines

`line`, `lines`, `linesByName`. Results include company data and computed line symbols based on repository helpers.

## Routes

`routes`, `connectedRoutes`, `estimateArrivalTimes`, `trainRoute`. Paging tokens are currently empty (pagination not implemented).

## `trainRoute`

Takes the line group's stops from the repository *before* any enrichment, slices them to the requested `fromStationId`–`toStationId` range (reversing when the request runs backwards), and only then attaches lines, companies, station numbers, train types, and nearby bus routes. Enrichment is per-station and independent, so slicing first does not change any segment; enriching the whole line group first made a three-station request cost the same as a 250-station one. Keep the order — the cost of this query must stay proportional to the requested range, not to the line group.

The optional `model` argument (`TrainRouteModel`) picks how the segment values are computed. `Legacy`, the default, keeps the values from when the query was added (#1568): `dto::simulation::resolve_speed_profile` supplies the speed and acceleration, and `arrivalCumulativeMinutes` / `departureCumulativeMinutes` stay `null`. Older TrainLCD/MobileApp builds run auto mode on these values, so do not change them; `Legacy` reads frozen copies of the speed tables (`domain/legacy_speed_table.rs`) so that recalibrating the estimation does not move it.

`Estimated` (TrainLCD/MobileApp's auto mode and GPX generation, so that auto mode, ETA, and GPX take the same time) runs `arrival_estimation` — the model the speed tables are calibrated against — on the same pre-enrichment slice with the same calibration and distances as `estimateArrivalTimes` (with `legs`, it reuses `estimate_connected_route_arrival_times`, so the values equal `estimateArrivalTimes` given the same `legs`). It then replaces each segment's `stops`, speed, and acceleration with the estimator's and fills the two cumulative fields. A route containing a bus station keeps the `Legacy` values, because the estimator's kinematics do not apply to buses.

## Coordinate lookups

`index::nearest` (k nearest, used by `stationsNearby`) and `index::within_radius` (everything inside a radius, used by the nearby-bus-stop enrichment) both go through a per-transport-type grid index (`Grid`, CSR over 0.05° cells) instead of scanning the whole station table. The packer stores only occupied cells in latitude/longitude order, with a contiguous slice of station row IDs per cell. Coordinate lookups borrow the two tables directly from Wasm, including during transfer enrichment. `nearest` searches a radius, widens it while fewer than `limit` stations fall inside, and stops once the radius covers the index — anything outside a radius that already holds `limit` hits cannot be in the top `limit`.

With `transportType` omitted it returns rail stations first and bus stops after, each group sorted by distance — the pre-Workers SQL's `ORDER BY transport_type, distance`. The limit applies to the merged order, so `nearest` fills it with rail and only asks the bus grid for the remaining slots; a location with `limit` rail stations returns no bus stops at all. Ties on distance break on `station_cd` so the order does not depend on an unstable sort. Every station lookup by coordinates runs on every request that enriches rail stations with nearby bus routes, so keep new coordinate queries on the grid rather than adding another full scan.

## Train types

`stationTrainTypes`, `routeTypes`. Train types aggregate by line group and include related lines plus optional train type metadata. Rail variants use `TrainTypeKind::{Default, Branch, Rapid, Express, LimitedExpress, HighSpeedRapid, CommuterRapid}` (0-6); bus variants use `BusRoute` (7), which represents a `(route_id, shape_id)` operation pattern (e.g. 循環 / 短ターン / 支線) generated automatically from the configured GTFS bus feeds and the converted Tokyu Bus JSON.

For Nagoya City Bus, `stationTrainTypes` lists patterns at the selected pole first, followed by patterns from other poles on the same line at that stop.

For manual rail choices, `routeTypes` and `connectedRoutes.legs.trainTypes` use the full line group's stored stop order to determine travel direction, including when `viaLineId` is set. Before merging equivalent stopping patterns, they check the optional `manual_direction` in `data/route_service_rules.csv` and the endpoint permissions in `data/route_stop_rules.csv`. Pickup uses the type at the origin and drop-off uses the type at the destination. Intermediate stops do not restrict a through ride. A `requires_timetable` flag alone does not remove a manual choice.

## Default rail train types

`preprocessor` fills every active rail line containing at least one station with no `station_station_types` row with a deterministic, complete all-stop group. The generated rows exist only in `generated/*.csv`; canonical CSV files remain unchanged. `type_cd=100` represents 「普通」 and `type_cd=101` represents 「各駅停車」. An existing 100/101 assignment on the line takes precedence; otherwise the label is selected per line through `LOCAL_SERVICE_RAIL_LINE_IDS` in `preprocessor/src/rail.rs`. Generated `line_group_cd` values use `1,000,000,000 + line_cd`; generation fails on a collision. Bus lines are excluded and continue to use their GTFS-derived `BusRoute` groups.

## GTFS bus integration

`preprocessor/src/gtfs/` reads the GTFS feeds into an in-memory representation and then projects them onto the shared `stations` / `lines` / `types` / `station_station_types` tables (`gtfs/integrate.rs`). The shared importer builds patterns from routes, stops, trips, and stop_times. It also reads optional `translations.txt` entries for stop names. Feed-specific normalization can also read feed_info to identify a particular edition. Every configured GTFS feed is imported, including Seibu Bus and Keio Bus (both downloaded from ODPT with `ODPT_ACCESS_TOKEN`).

Tokyu Bus ordinary-route `BusroutePattern`, `BusstopPole`, and `BusTimetable` JSON are converted into the same representation; pattern IDs become `shape_id` values so route variants remain queryable as bus TrainTypes. Hokkaido Chuo Bus and Hokkaido express bus trips without a shape ID derive a pattern key from the ordered stop IDs, preserving different stop orders.

Registered Gunma, Kanagawa, Osaka, Aichi, Saitama, and Chiba feeds assign prefecture codes from stop coordinates, including stops across prefecture borders. For stops outside the coastline polygons, a registered feed can specify `stop_prefecture_fallbacks` keyed by source stop_id. Use a verified municipality code to determine the prefecture. Coordinate matches take priority. Seibu Bus and Tokyu Bus ordinary routes also use stop coordinates, retaining the historical Tokyo code when coordinates cannot be resolved.

Registered feeds with multiple operators use an `agencies` map keyed by the source `routes.txt` agency_id. Each entry supplies company_cd and company metadata. An unmapped operator fails the import. The Hokkaido express feed maps each route to the company specified by its `agency_id` and rejects unknown agencies.

The Tokyu-operated Ota, Shinagawa, and Meguro community buses use their official GTFS feeds and matching JSON routes are excluded to prevent duplicates. `ODPT_ACCESS_TOKEN` is required for authenticated sources; without it those feeds are skipped with a warning rather than failing the build. Stops whose Tokyu JSON records omit coordinates remain available to name and route queries but not coordinate searches. `transport_type` (0: rail, 1: bus) on both `stations` and `lines` keeps rail and bus records queryable side by side.

Registered feeds may explicitly select `normalization: "daito_2026"` for the Daito FY2026 source defects: Shift_JIS trips, omitted trailing optional trip fields, and the three known decimal-comma stop rows. The profile rejects unexpected headers, widths, and undecodable bytes; it does not relax parsing for other feeds.

The Isesaki Aozora registration selects `isesaki_aozora_2026`. For feed version `20260617_001`, it corrects eight south-loop trips in the extracted `trips.txt` before route validation. See the [feed notes](../data/gtfs-feeds/README.md) for the city timetables and update procedure.

The [Chutetsu Bus](https://loc.bus-vision.jp/gtfs_v2/chutetsu/gtfsFeed), [Okaden Bus](https://loc.bus-vision.jp/gtfs/okaden/gtfsFeed), and [Kyushu Sanko Bus](https://km.bus-vision.jp/gtfs/sankobus/gtfsFeed) editions have gaps in their year-end data. The importer handles these in memory, leaving the cached files intact.

- Chutetsu lists six dated routes without trips in each edition. Between `20261201_20261225` and `20261201_20261226`, eight trips returned on `4_703_20261231` and `4_304_20261231` lost its trips. Only the seven IDs affected across both editions may lack trips in `registered.rs`. Any route with a trip still needs a stop pattern.
- Okaden (`20261228_20261228`) has 35 stop times for `1191_1104416_20261231` without a matching trip. The importer logs the number of rows skipped while this trip is missing. Each stop must still exist and each sequence must be valid.
- Kyushu Sanko (`20261204_20261225`) lists 70 stop times for five missing trips. Each ends at the undefined stop `6820_0`. While reading `trips.txt`, `parse.rs` removes every ID present in the file from the five candidates, even if its route reference is invalid. Only rows for the remaining missing IDs may bypass the reference error. Stop sequence validation still runs first.

On a fresh import, restored IDs follow the normal rules automatically. Review these ID lists when the publishers retire the affected editions. The deployment check still rejects skipped feeds.

GTFS IDs are namespaced per feed before import to avoid cross-operator collisions. `line_cd` (100,000,000+), `station_cd` / `station_g_cd` (200,000,000+), and bus `type_cd` / `line_group_cd` (100,000,000+) are all deterministic fnv1a hashes that stay clear of the rail data ranges. Disable the entire bus pipeline with `DISABLE_BUS_FEATURE=true`.

## Bus stop translations (readings & English)

GTFS-JP `translations.txt` layouts differ per feed, so `load_translations` (`preprocessor/src/gtfs/parse.rs`) resolves columns by header name (Seibu ships 6 columns without `record_sub_id`; Keio and the Tokyu community feeds ship 7) and indexes each `stop_name` translation under both keys it may use: `record_id` (== the stop_id, Seibu — with the "-NN" pole suffix also mapped to the parent stop_id) and `field_value` (== the Japanese stop_name, Keio / Tokyu community, where `record_id` is left empty).

`load_stops` then looks a stop's translation up by stop_id first, then by name. Keying only by `record_id` would silently drop every field_value-keyed feed, leaving `station_name_k` filled with the kanji stop_name and `station_name_r` empty. Readings arriving as half-width katakana (`ﾆｼﾊﾁｵｳｼﾞ`, Keio / Tokyu community) are folded to full-width via `romaji::to_fullwidth_katakana()` before storage.

## Bus English-name fallback

When a feed provides no English (`en`) translation for a stop — e.g. Tokyu Bus ordinary-route JSON, which carries only `dc:title` and `odpt:kana` — `stationapi/src/domain/romaji.rs::romaji_display_name()` derives a modified-Hepburn romanization (with macrons for long vowels, matching the curated rail style: Tōkyō / Kyōto / Shin-Ōsaka) from the kana reading, and the GTFS reader fills `stop_name_r` with it. The fallback never overwrites a real `en` value, and a reading with no convertible kana stays `NULL` rather than emitting a partial transcription.

Because `stop_name_r` is the single upstream source that fans out into the `stations` projection, `search_by_name`, and the romanized bus route/headsign names, this supplements every English-facing surface at once. When projecting into `stations`, `station_name_rn` is filled with the plain-ASCII spelling via `romaji::strip_macrons()` (Tōkyō → Tokyo), mirroring the rail dataset's `_r` (macron) / `_rn` (macron-free) column pair.

## Track distances

`Station.trackDistanceFromPrevious` is the track length in meters from the station before it in the returned list, for clients that total a ride's distance (TrainLCD/MobileApp's ride log). It is distinct from `trainRoute`'s `distanceFromPrevious`, which stays the straight-line distance the app's running simulation relies on.

The arrival estimation (`estimateArrivalTimes` and `trainRoute` with `Estimated`) uses the track length as the running distance (straight line × detour factor where none exists) together with the recalibrated speed tables (`speed_table` / `segment_speed_table`, `SpeedCalibration::Recalibrated`); `scripts/compute_speed_table.py` fits those tables with the same distances, so it needs `generated/` from `make data`. The ride times of `trainRoute` with `Legacy` keep the original estimation (straight line × detour factor and the frozen tables in `domain/legacy_speed_table.rs`, the `EstimationParams` default), so recalibration does not change Legacy trainRoute ride times. Connected route search uses the same track distances and recalibrated estimation as ETA, so recalibration can change its evaluated times and ranking.

Only `lineStations`, `lineGroupStations`, `trainRoute`, and `stations(ids)` fill it (`attach_track_distances` in `QueryInteractor`, called once the order is final). `stations(ids)` returns the stations in the order of `ids` — the repository keeps that order and enrichment never reorders — so a client passing a route's station IDs (MobileApp's `sids` deep links) gets the lengths between IDs adjacent in that order; a pair that is not adjacent in the track data (an ID list skipping stations) is `null`. The first station, the first station of each `trainRoute` leg, sections without N02 geometry, and every other query return `null`, and clients fall back to the straight line there.

`preprocessor/src/track/` builds an undirected graph from N02's `RailroadSection` LineStrings, collects every pair adjacent in a line's `(e_sort, station_cd)` order or a line group's `station_station_types.id` order (with and without closed stations, plus the seam of loop services within 3 km), snaps each station to every track within 500 m, and takes the Dijkstra path minimizing `2 × snap offset + track length` — snapping to the nearest track alone picks another line of the same operator at large stations (Honmachi) and detours through a transfer station.

It first measures on the operators of both stations' companies (`OPERATOR_ALIASES` maps companies whose name differs from N02's), then retries on every operator for lines running on another company's track; a path longer than max(3 × straight, straight + 5 km) counts as unmeasured, and a result shorter than the straight line is raised to it. Pairs in one station group are 0.

`build.rs` writes the sorted pairs to `connections.bin`, and `index::track_distance` binary-searches it, so no index is built at isolate start.

When bumping the N02 edition, change the URL and cache directory in `preprocessor/src/track/mod.rs` and the `Cache N02 railway data` step in `.github/actions/build-worker/action.yml` together and compare the unmeasured count in the `preprocessor` log. `docs/architecture.md` (駅間の線路の長さ) has the details.

## TTS metadata

`Station`, `StationNested`, `Line`, `LineNested`, `TrainType`, and `TrainTypeNested` expose `name_ipa` / `name_roman_ipa` plus `name_tts_segments` for multi-segment pronunciation output. Use `name_tts_segments` when clients need per-token SSML construction for mixed-language names such as `Kasai-Rinkai Park`.

## Connected routes

Frequency-based RAPTOR evaluates the actual service using ETA's track distances and `routing_estimation_params()`. It returns `recommendedGroupId` for each leg and `totalSeconds` for each route; clients must use the evaluated service for their default selection. `trainTypes` remains the manually selectable alternatives, including the evaluated group even if routeTypes dedup omitted it. Do not rescore a truncated candidate set using local defaults.

For line groups with a verified `service_direction`, `routeTypes` and `connectedRoutes.legs.trainTypes` check the full stop order before merging equivalent patterns, even with `viaLineId`. Automatic search scans only the permitted direction, so the recommended group and duration come from the same valid ride. Both direct and transfer checks in `stationsByName` respect that direction. See [the Sōya audit](route-service-audit.md#特急宗谷の運転方向).

`data/route_service_rules.csv` controls service exclusions and wait overrides for connected-route search without a requested departure date or time. These rules do not evaluate operating availability from timetable dates or departure times. A `requires_timetable` service is excluded as a whole before this timetable-free search and from the reachability topology; it is not admitted based on its operating hours. `data/route_stop_rules.csv` controls directional pickup/drop-off. Validate both with data_validator. Legacy trainRoute and the ETA calibration remain unchanged.

Normal and single-pass-line pattern scans are O(n), using monotone boarding queues. Multiple-pass-line patterns retain all boarding candidates and use O(n²) compiled interval tables/scans. Search keeps the original six-ride and eight-search limits; alternative searches deduplicate ban sets and rank before taking six results. See docs/route-search.md for costs, pruning, and limitations.
