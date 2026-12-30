# StationAPI アーキテクチャドキュメント

> 最終更新: 2026年9月29日

## 目次

- [概要](#概要)
- [全体構成](#全体構成)
- [レイヤー構造](#レイヤー構造)
- [データパイプライン](#データパイプライン)
- [インメモリ索引](#インメモリ索引)
- [乗換経路探索](#乗換経路探索)
- [GraphQL とスキーマ一致の担保](#graphql-とスキーマ一致の担保)
- [命名規則](#命名規則)
- [データフロー](#データフロー)
- [ディレクトリ構造](#ディレクトリ構造)
- [運用](#運用)
- [関連ドキュメント](#関連ドキュメント)

---

## 概要

日本の鉄道駅とバス停の情報を返す GraphQL API です。Cloudflare Workers 上で
動作し、鉄道データと検索索引は WASM に置きます。バスの停車順と系統情報は、路線ごとに WASM か Static Assets に置きます。
**サーバープロセスもデータベースもありません。**

以前は、オンプレミスのサーバーが PostgreSQL からデータを読んで gRPC-Web で
返し、クライアントは BFF (TrainLCD/BFF) が GraphQL に変換したものを使って
いました。gRPC-Web を使い続ける理由がなかったため、GraphQL を直接返す構成に
改め、BFF も廃止しました。

### 技術スタック

| 用途 | 採用しているもの |
|---|---|
| 実行環境 | Cloudflare Workers (wasm32-unknown-unknown) |
| API | GraphQL ([async-graphql](https://github.com/async-graphql/async-graphql) 7) |
| データ | `generated/*.csv` から生成する WASM と Static Assets |
| データ生成 | `preprocessor` crate (Rust のみで実装) |
| デプロイ | wrangler |

データベースを使わないので、`sqlx` も接続プールもありません。駅名・座標検索には埋め込み索引を使い、バスの停車順は対象路線のファイルを取得して検索します。

---

## 全体構成

```txt
  data/*.csv          GTFS (ZIP)        ODPT (JSON)      N02 (GeoJSON)
  鉄道の正本データ      バス 6 フィード      東急バス          国土数値情報の線路
      │                    │                 │                 │
      └────────────────────┴─────────────────┴─────────────────┘
                           │
                 ┌─────────▼──────────┐
                 │   preprocessor     │  Rust のみで実装。各駅停車の
                 │   (ビルド時ツール)  │  系統生成、駅間の線路の長さの
                 │                    │  計算、GTFS の統合を行う
                 └─────────┬──────────┘
                           │
                    generated/*.csv     8 テーブル
                           │
                 ┌─────────▼──────────┐
                 │  build.rs          │  CSV を OUT_DIR に配置し、sst と
                 │                    │  connections を固定長バイナリに変換
                 └─────────┬──────────┘
                           │
                 ┌─────────▼──────────┐
                 │  worker-build      │
                 └─────────┬──────────┘
                           │
             WASM + bus assets ──────► Cloudflare Workers
                                          │
                                     GraphQL (POST /)
                                          │
                                       TrainLCD
```

データの更新時は WASM とバスのファイルを同じ Worker バージョンとしてデプロイします。

---

## レイヤー構造

```txt
┌──────────────────────────────────────────────┐
│ Presentation (src/graphql/)                   │  async-graphql のリゾルバと型
│   Query / 型 / enum / スカラー                 │
├──────────────────────────────────────────────┤
│ Model (stationapi/src/model.rs)               │  API が返す値の型
├──────────────────────────────────────────────┤
│ UseCase (stationapi/src/use_case/)            │  クエリの処理、
│   QueryInteractor / DTO 変換                   │  IPA・TTS の生成
├──────────────────────────────────────────────┤
│ Domain (stationapi/src/domain/)               │  エンティティ、経路探索、
│   entity / repository トレイト / 速度表        │  到着時刻の推定、正規化
├──────────────────────────────────────────────┤
│ Index (src/index.rs, src/repository.rs)       │  埋め込みデータの索引と
│                                               │  repository トレイトの実装
└──────────────────────────────────────────────┘
```

`stationapi` crate は Domain / UseCase / Model だけを含むライブラリで、
Worker と preprocessor の両方から使われます。wasm32 向けにビルドできなければ
ならないため、I/O を伴う依存は追加しません。

### Domain 層 (`stationapi/src/domain/`)

エンティティ、リポジトリの抽象、そして純粋な計算処理 (haversine 距離、
経路探索、到着時刻の推定、速度表、ローマ字・IPA 変換、検索用の正規化) を
置いています。

### UseCase 層 (`stationapi/src/use_case/`)

`QueryInteractor` が repository トレイトを通してデータを集め、駅に路線・
事業者・列車種別の情報を付け加えます。N+1 問題を避けるため、関連データは
常にまとめて取得します。

DTO (`use_case/dto/`) はドメインエンティティを Model に変換します。IPA と
TTS セグメントもここで生成します。

### Model 層 (`stationapi/src/model.rs`)

API が返す値を表す型です。もともとは prost が `.proto` から生成していた型
です。gRPC をやめた後も、IPA・TTS の生成がこの型への変換処理に組み込まれて
いるため、ドメインエンティティと GraphQL 型の間の層として残しています。

### Presentation 層 (`src/graphql/`)

`async-graphql` の Query リゾルバと型定義を置いています。Model を GraphQL 型に
変換するのもこの層です。

### Index 層 (`src/index.rs`, `src/repository.rs`)

埋め込まれた CSV は、isolate の中で最初に必要になったときに一度だけパースし、
`OnceLock` に保持します。`src/repository.rs` は 4 つの repository トレイトを実装しているので、
UseCase 層からはデータベースを使っていた頃と同じインターフェースに見えます。

---

## データパイプライン

`data/*.csv` をそのまま Worker に渡すと、**本番とは異なる挙動になります。**

- 列車種別を持たない路線には、各駅停車の系統を補う必要があります (約 2,400 行。
  有効な駅の約 21% が該当します)。これらの行は `data/*.csv` には含まれて
  いません
- バス停・バス路線・バス系統は、GTFS と ODPT の JSON から生成する必要が
  あります
- 隣り合う駅のあいだの線路の長さは、国土数値情報の鉄道データから求める必要が
  あります

これらを担うのが `preprocessor` crate です。

```bash
make data     # cargo run --profile tool -p stationapi-preprocessor
```

処理の流れは次のとおりです。

1. `data/*.csv` を読み込む (`#` で始まる列は読み込まない)
2. 各駅停車の系統を生成する (`generate_virtual_local_rail_services`)
3. 国土数値情報の鉄道データ (N02) を取得し、隣り合う駅のあいだの線路の長さを
   求める (`track::generate_connections`。[駅間の線路の長さ](#駅間の線路の長さ))
4. GTFS フィードを取得・展開して読み込む (都営バス・西武バス・京王バスと、
   東急バスが運行する大田区・品川区・目黒区のコミュニティバス、名古屋市SRT)
5. 東急バスの ODPT JSON を読み込む (7 日間キャッシュする)
6. 名古屋市バス、北海道中央バス、北海道高速バス、じょうてつバス、千代田区「風ぐるま」、小田急バス、西東京バス、港区「ちぃばす」、文京区「Bーぐる」の GTFS をこの順に取得・展開して読み込む
7. [追加フィードの設定](../data/gtfs-feeds/)をファイル名順に読み込み、既存フィードの後に取り込む。追加フィードは停車順から運行パターンを作る。
   季節路線を路線一覧に残すフィードでは、設定で便のない路線だけを停車順の検証前に除外できる。
   大東市の令和8年度フィードには明示設定で専用正規化を適用する。文字コード・末尾任意列・既知3行の座標表記だけを補正し、通常パーサーの検証は維持する。
   伊勢崎市「あおぞら」は[対象版の南巡回8便](../data/gtfs-feeds/README.md)の路線IDを読み込み前に補正する。北巡回と南巡回を別路線として検証し、どちらも始発・終着の伊勢崎駅南口を停車順に残す。
8. バスのデータを lines / stations / types / station_station_types に統合する
9. `generated/*.csv` に書き出す (8 テーブル)

配布元が運休を案内している路線が静的フィードに残る場合、追加フィードの設定でその路線と便・停車時刻を取り込みから除外できます。
山交バス天童～北町線の「老野森三丁目」は [2027年4月1日の廃止](https://www.yamagatakotsu.jp/blog/2026/12/202741.html) に合わせ、登録フィードの4路線IDと2停留所IDに限定して停車時刻を除外します。配布元が更新済みなら何も除外されません。同じ停留所を使う他路線は維持し、この補正は施行日以降に適用します。
群馬・神奈川・大阪フィードの停留所は行政区域の境界と座標を照合し、県外の停留所にも所在地の都道府県コードを割り当てます。

取得に失敗したフィードは、警告を出して飛ばします。GTFS の読み込みに失敗した場合は、
警告を出し、失敗前に読み込んだデータが出力に残ることがあります。バスの取り込みが
有効で、GTFS と ODPT JSON のどちらからも路線を 1 つも取り込めなかった場合は、
前処理がエラーで終了します。デプロイ用のワークフローでは、
フィードの取得・読み込みの失敗や必須ファイルの欠落を検出すると失敗させます
(`fail-on-missing-bus-feeds`)。

`station_station_types.id` はそのまま停車順として使われるため、行の順序に
意味があります。書き出すときは必ず `id` の昇順に並べます。

### バスデータの出典とライセンス

ビルド時に `src/pack_bus_licenses.rs` が `data/gtfs-feeds/*.json` と
`data/1!companies.csv` から公開用の表を作ります。全登録から事業者コードを解決し、
フィード名、登録 ID の順で並べます。登録を基準にするため、ダウンロードやキャッシュの状態には依存しません。
取得用の `url` や認証情報は表に含めません。

`Query.busDataLicenses` は Wasm 内の表を直接参照します。クエリ実行時に JSON の読み込みや
外部への問い合わせは発生しません。MobileApp は一覧を開いた時に取得し、端末で検索と表示を行います。

### 駅間の線路の長さ

`Station.trackDistanceFromPrevious` は、返す駅の並びで直前にある駅からの
線路の長さ (メートル) です。`trainRoute` の `distanceFromPrevious` は駅の座標
どうしの直線距離なので、カーブの多い区間では実際より短く出ます。こちらはその
代わりに、乗車距離を集計するクライアントが使います。

値は、国土数値情報の鉄道データ (N02、国土交通省、CC BY 4.0) の線路区間
(`RailroadSection`) から preprocessor で求め、`generated/connections.csv`
(`station_cd1 < station_cd2`、整数メートル) に書き出します。

1. **グラフ**: 線路区間の LineString を、頂点を座標 (小数第 5 位) で同一視した
   無向グラフにする。N02-25 で頂点 約 38 万、辺 約 38 万
2. **駅の組**: API が返す駅の並びで隣り合う鉄道駅の組を集める。並びは路線の
   `(e_sort, station_cd)` 順と系統の `station_station_types.id` 順で、廃止駅を
   除いた並びと除かない並びの両方を使う。環状運転の系統は、末尾駅と先頭駅が
   3km 以内なら継ぎ目の組も含める (`trainRoute` は継ぎ目をまたいで切り出す
   ため)。同じ駅グループの組 (直通運転の境界駅) は 0 にする
3. **駅を線路へ寄せる**: 駅から 500m 以内の辺をすべて候補にし、
   「寄せた距離 × 2 + 線路上の距離」が最小になる組を Dijkstra で探す。最も
   近い線路だけに寄せると、大きな駅で同じ事業者の別路線 (本町の御堂筋線と
   四つ橋線など) に寄って乗換駅をまわる遠回りが出るため
4. **事業者で絞る**: まず両駅の路線の会社の線路だけで測る。N02 の事業者名と
   会社名 (`company_name_h` から「株式会社」を除いたもの) が違う会社は
   `OPERATOR_ALIASES` で対応させる。他社の線路を走る路線 (北陸新幹線の
   上越妙高以西、相鉄・JR直通線など) はそれでは寄せられないので、全事業者の
   線路で測り直す
5. **打ち切りと下限**: 線路上の距離が直線距離の 3 倍と直線距離 + 5km の大きい方を
   超えたら、線形が途切れて大回りしたものとみなして測れなかったことにする
   (実在の最大は木次線の出雲坂根〜三井野原の約 3.6 倍)。線路の長さは直線距離より
   短くならないので、駅の座標のずれで短く出た値は直線距離で抑える

2026 年 9 月時点のデータでは、約 11,000 組のうち約 10,400 組を計算でき、
測れなかった約 290 組のほとんどは N02 に線路が残っていない廃線の駅でした
(営業中の駅どうしは 2 組)。実キロと比べると、東海道・山陽新幹線の東京〜博多が
1,066km (実キロ 1,069km)、石勝線のトマム〜新得が 33.8km (営業キロ 33.8km) です。
preprocessor の実行は 1 秒ほどです。

`data/8!connections.csv` に書いた行は計算結果より優先します。N02 の線形や駅の
座標のずれで値が実際と合わない区間は、ここで直します。

Worker では `build.rs` が 1 行 = `i32` 3 つの固定長バイナリ (`connections.bin`、
約 130KB) に変換し、組の昇順に並べます。ランタイムは索引を作らずに二分探索で
引くので、コールドスタートの費用は増えません。値を埋めるのは、並びを返す
`lineStations`・`lineGroupStations`・`trainRoute`・`stations(ids)` だけです
(他の問い合わせでは直前の駅が無いので `null`)。`stations(ids)` は駅を指定した
ID の順に返すので、経路の駅を順に渡すクライアント (MobileApp の `sids` 形式の
ディープリンク) は、その順で隣り合う組の長さを受け取れます。途中の駅を省いた
並びなど、線路のデータ上で隣り合わない組は `null` です。`trainRoute` を `legs` で呼んだ場合は、各区間の
先頭の駅も `null` になります。

N02 は `data/N02-25/` にキャッシュします (git 管理外。CI では `actions/cache` で
保存します)。取得できなかった場合、preprocessor は失敗します。版を上げるときは
`preprocessor/src/track/mod.rs` の URL とキャッシュ先、`.github/actions/build-worker/action.yml`
のキャッシュを揃えて変え、測れなかった組の件数を確かめてください。

### バスのコード生成

バス由来のレコードには、FNV-1a ハッシュを使って、鉄道と重ならない値域の
コードを決定的に割り当てます。実行するたびに同じ値にならなければならない
ので、`DefaultHasher` は使いません。

| 対象 | 値域 | ハッシュの入力 |
|---|---|---|
| `line_cd` | 100,000,000〜 (1,000 万件分) | `route_id` |
| `station_cd` | 200,000,000〜 (1 億件分) | `(stop_id, route_id)` |
| `station_g_cd` | 200,000,000〜 (1 億件分) | `stop_id` (上下線などのポールをまとめた代表の停留所) |
| `type_cd` | 100,000,000〜 (1 億件分) | `(route_id, shape_id)` |
| `line_group_cd` | 100,000,000〜 (1 億件分) | `(route_id, shape_id)` |

ハッシュなので、別々の入力が同じ値になることがあります (実データでも、都営
バスと西武バスの停留所で `station_cd` が 1 件衝突していました)。`station_g_cd`
以外は、衝突したら次の空き値にずらして必ず一意にします。`station_g_cd` は
停留所をまとめるためのキーで一意である必要がないため、ずらしません。

### 環境変数

| 変数 | 効果 |
|---|---|
| `ODPT_ACCESS_TOKEN` | 認証が必要な ODPT フィード（西武バス・京王バス・東急バス系・小田急バス・西東京バス）の取得に使います。未設定でも、未展開の認証不要フィードは取得します。認証付き GTFS は展開済みデータ（`data/*-GTFS/`）を使い、東急バスの ODPT JSON は期限切れも含めてキャッシュの読み込みを試みます。取得に失敗したフィードは警告してスキップします。GTFS の読み込みに失敗した場合は警告を出し、失敗前に読み込んだデータが出力に残ることがあります。 |
| `DISABLE_BUS_FEATURE` | `true` (または `1`) にするとバスを取り込まない (鉄道のみ) |

`ODPT_ACCESS_TOKEN` に空文字列を設定すると、期限切れの ODPT JSON キャッシュは
使わず、空のトークンで取得を試みます。`build-worker` は `odpt-access-token` の
入力を省略すると、環境変数に空文字列を渡します。

---

## インメモリ索引

PostgreSQL のクエリは、次のように置き換えています。

| PostgreSQL | Worker |
|---|---|
| `point(lat,lon) <-> point()` | グリッド索引 (`Grid`) で探索半径の内側だけを調べ、haversine で距離を計算する |
| `pg_trgm` の GIN インデックス | 全件走査と `contains()` |
| `station_station_types` の JOIN | 駅ID順の停車表と系統ID順の索引を二分探索 |
| `connections` の参照 | 並べ済みの固定長バイナリを二分探索 ([駅間の線路の長さ](#駅間の線路の長さ)) |

駅・停留所のレコードはビルド時に入力順で固定長の表に書き出します。
各行は駅ID・路線ID・並び順・属性表の参照先・最初の系統IDの20バイトです。座標、名称、
のりばコードなどの属性がすべて一致する停留所は、同じ属性行を参照します。
座標は元の `f64` の精度で保持します。Worker はこれらの表を WASM の
埋め込み領域から直接読み、初回検索時の全駅分のヒープ確保を省きます。

バス路線の全系統がその路線内で完結する場合、停車順と系統情報を路線単位で Static Assets にまとめます。
Worker は WASM 内の索引で路線IDまたは系統IDからファイルを特定し、`BUS_ASSETS` で取得します。
複数路線にまたがる系統が一つでもあれば、関係する各路線の全系統を WASM に埋め込みます。これには各路線内で完結する系統も含まれます。

路線索引には全国の鉄道路線とバス系統を保持します。索引の各路線では、
所属駅を表す `Line.station` にポインタ1個分の領域を使います。
駅データ本体は、クエリの応答に駅を含めるときに確保します。

### 座標による検索

座標による検索は、`src/index.rs` の 2 つの関数で行います。

- `nearest`: 近い順に `limit` 件を返します (`stationsNearby`)
- `within_radius`: 半径内のものをすべて返します (鉄道駅に近傍のバス停を
  付けるとき)

どちらも全件は走査せず、鉄道とバスで別々に作ったグリッド索引 (`Grid`) を
使います。グリッドは緯度経度 0.05° (約 5.5km) 四方のマスで、マスごとの駅を
ビルド時にまとめます。駅のあるマスの緯度・経度と行番号配列への開始位置を保存し、
Worker は指定範囲のマスを二分探索して、その範囲の駅だけを調べます。

`nearest` は半径 1km から探し始め、半径の内側に `limit` 件そろわなければ
半径を 4 倍ずつ広げます。半径の内側に `limit` 件そろえば、その外側の駅が
上位 `limit` 件に入ることはないためです。索引の範囲全体を覆っても足りない
場合は、その時点の結果を返します。`transportType` を省略した場合は、移行前の
SQL (`ORDER BY transport_type, distance`) と同じく、鉄道駅を先に、バス停を
後に並べます。件数の上限は並べた後の全体にかかるので、まず鉄道駅で埋め、
残りの枠の分だけバス停を探します。距離が同じ場合は `station_cd` の順に
並べ、結果が不安定なソートに左右されないようにしています。

鉄道駅を返すクエリでは、近傍のバス停を付けるために駅ごとに座標検索が
走ります。座標による検索を追加するときは、全件走査ではなくこのグリッド
索引を使ってください。

### 名前による検索

名前による検索 (`search_by_name`) は、駅名・読み・ローマ字・中国語・韓国語の
いずれかに部分一致する駅を、全件走査で探します。`pg_trgm` は
`LIKE '%...%'` を高速化するためのインデックスで、類似度検索に使っていた
わけではありません。そのため `contains()` でも論理的に同じ結果になります。
正規化には domain 層の `normalize_for_search` をそのまま使います。
各検索対象での完全一致・前方一致・部分一致のうち最も強い一致を順位に使い、
同順位では駅グループID・駅名・駅ID順に並べます。一致度は候補ごとに一度だけ
計算します。到達可能性による絞り込みと件数上限は呼び出し側で適用するため、
「原」のような短い完全一致の駅名も部分一致の候補に押し出されません。

### 停車駅 (`station_station_types`)

ビルド時に停車表を駅ID順に整列し、系統IDと停車順で引ける索引を作ります。
各行には `station_cd`、`type_cd`、`line_group_cd`、`pass`、元の `id` を
32ビット整数で保存します。バスのファイルを分割しても、公開IDと系統内の停車順を保持できます。
近くの停留所がどの路線に停車するかはビルド時に集計し、接続路線の一覧を返すときに使います。

---

## 乗換経路探索

`connectedRoutes` は、乗換案内アプリと同じように、乗換を含む経路を自動で
探します。`routes` / `routeTypes` が出発駅と到着駅の両方に停車する系統だけを
返すのに対し、`connectedRoutes` は複数の系統を乗り継ぐ経路を返します。
実装は `stationapi/src/domain/route_search.rs` (純粋なロジック) にあります。
探索アルゴリズムの内部設計 (データ構造、走査の計算式、枝刈り、代替経路の
生成、決定性) は [乗換経路探索 (RAPTOR) の設計](./route-search.md) に
まとめています。

### レスポンスの形

アプリは列車 (系統) 1 本ごとに、「種別を選ぶ → `lineGroupStations` で系統
全体の駅を取得する → LCD 表示を動かす」という流れで動作します。乗換経路も
この流れで扱えるよう、経路は区間 (`legs`) のリストとして返します。各区間は、
その区間で乗車できる種別 (`trainTypes`。`routeTypes` と同じ形で、実在する
`groupId` を持つ) と、乗車駅・降車駅 (`Station`) を持ちます。乗車駅・降車駅は
探索で使った系統が走る路線の駅なので、乗換駅では、前の区間の降車駅と次の
区間の乗車駅が、同じ駅グループに属する別の駅になることがあります
(例: 丸ノ内線の赤坂見附 → 半蔵門線の永田町)。

```graphql
connectedRoutes(fromStationGroupId: Int!, toStationGroupId: Int!, viaLineId: Int, sortBy: ConnectedRouteSort): [ConnectedRoute!]!

enum ConnectedRouteSort { Recommended  ArrivalTime  TransferCount }

type ConnectedRoute { totalSeconds: Int!  legs: [RouteLeg!] }
type RouteLeg { recommendedGroupId: Int!  trainTypes: [TrainType!]  fromStation: Station  toStation: Station  stationGroupIds: [Int!] }
```

`stationGroupIds` は、乗車駅から降車駅までの駅グループ ID を進行順に並べた
もの (通過駅を含む) で、探索で使った系統の駅の並びをそのまま返します。
駅 ID ではなく駅グループ ID にしているのは、アプリが区間ごとに選ぶ種別
(手動で変更した場合) が、探索で使った系統とは別の路線を走ることがあるためです。
駅 ID は路線ごとに異なりますが、駅グループ ID ならどの種別の駅リストとも
照合できます。アプリはこの並びに沿って、選んだ種別の駅リストから駅を
取り出すので、環状線でどちら回りにするかをアプリ側で判断する必要は
ありません。同じ駅グループが 2 回現れる系統 (大江戸線の都庁前) では、
直前に取り出した駅に隣接するほうを選びます。

探索では、停車駅が同じ並行種別を一つの経路にまとめます。
`trainTypes` は手動で変更できる種別一覧です。`routeTypes` と同じ取得処理を使い、
探索した系統が集約で省かれた場合はその系統も加えます。
`recommendedGroupId` は探索で評価した系統です。アプリは既定選択にこの ID を
使います。`totalSeconds` は最初の待ち時間を除いた、乗換の徒歩と待ち時間を
含む秒数です。既定の各停に置き換えて順位を付け直す処理はありません。

`viaLineId` は `routeTypes` と同様に、検索結果でタップした駅の路線を指します。
指定すると、目的地にその路線の駅で到着する経路 (最後の区間がその路線を走る
経路) だけに絞り込みます。

`sortBy` は経路の並び順です。並べ替えはサーバー側で行います。どれを選んでも返す経路の集合は変わらず、
並びだけが変わります。

| `sortBy` | 並び |
|---|---|
| `Recommended` (省略時) | おすすめ順。「評価値 (最初の列車の待ち時間を含む所要時間の見込み) + 乗換 1 回につき 5 分」の小さい順 (後述) |
| `ArrivalTime` | 到着の早い順。同じなら乗換の少ない順 |
| `TransferCount` | 乗換の少ない順。同じなら到着の早い順 |

到着の早い順は、`estimateArrivalTimes` と同じ定義の所要時間 (最初の列車の
待ち時間は含めず、乗換ごとに徒歩時間と乗換先の待ち時間を加える) で並べます。
探索で選んだ `recommendedGroupId` の系統で見積もります。
ユーザーが別の種別へ変更した場合は、その種別の ETA を求め直します。
キーが同じ経路同士は、おすすめ順のまま並びます。

### 系統網

系統 (`line_group_cd`) ごとの停車駅の並びを 1 つのパターンとし、駅グループ
(`station_g_cd`) を乗換のノードとします。駅間の所要時間には
`arrival_estimation` の推定値を使います。環状線は 2 周分に展開し、継ぎ目を
またぐ乗車も同じ配列で計算できるようにしています。対象は鉄道だけで、バスは
含みません。

網は全系統の駅と区間時分表から構築します。最初に
`connectedRoutes` が呼ばれたときに `OnceLock` に構築し、isolate が生きている
間は使い回します。

### 探索 (RAPTOR)

時刻表のデータを持たないため、運行頻度に基づく RAPTOR で探索します。
ラウンド k では「k 本目の列車に乗った時点」での最良値を求め、前のラウンドで
値が改善した駅を通るパターンだけを走査します。各ラウンドでの目的地の値が、
そのまま「k 本以内の乗車で到達できる最良値」になるので、所要時間と乗換回数の
パレート解が得られます。

評価値 (秒) は次の合計です。

| 項目 | 値 |
|---|---|
| 乗車時間 | `arrival_estimation` の推定値 (停車時間・通過を含む) |
| 乗車ごとの待ち時間 | 特急・新幹線 15 分 / 急行・新快速クラス 5 分 / その他 3 分 |
| 乗換の徒歩時間 | 3 分 |

待ち時間を加えないと、本数の少ない特急が「直通で速い」と評価され、
東京 → 渋谷で山手線より成田エクスプレスを勧めてしまいます。

### 代替経路と並び順

パレート解には、最速の経路と乗換が最も少ない経路しか含まれません。そこで、
見つかった経路の区間を 1 つずつ禁止して再探索します (Yen の k 最短経路
アルゴリズムの簡略版。探索は初回を含めて最大 8 回)。禁止するのはその区間の並行系統 (同じ
乗車駅と降車駅に停車する快速・各停など) で、区間内のどの駅からも乗車でき
ないようにします。乗車駅だけを禁止すると、別の列車で 1 駅進んでから同じ
新幹線に乗る経路が出てきてしまうためです。

順位は「評価値 + 乗換 1 回につき 5 分」で決め、最大 6 件を返します。代替
経路のうち、この順位の値が最良の経路の 1.15 倍 + 15 分を超えるものと、
乗換回数がパレート解の最多乗換回数より 2 回以上多いものは捨てます。乗車
本数を増やしても順位の値が良くならないパレート解 (1 分縮めるために乗換を
重ねる経路) も捨てます。

代替経路のうち、別々の区間で同じ駅グループに停車するものも捨てます。区間を
禁止して再探索すると、「1 駅戻って同じ列車に乗り直す」逆戻りの経路が代替
経路として出てくるためです (例: 大宮から土呂へ行き、大宮に停車する列車で
東京へ向かう)。通過した駅は数えません (急行で通過した駅に、先の駅から
戻るのは実際にある乗り方です)。1 つの区間の中で同じ駅に 2 回停車するのは
実在する運行 (大江戸線の都庁前など) なので、除外しません。初回探索の
パレート解 (最適解) にはこの除外を適用しません。適用すると、逆戻りでしか
到達できない駅が、`stationsByName` では「行ける駅」として返るのに、経路が
0 件になってしまうためです。

### 到着見込みと走行区間 (`estimateArrivalTimes` / `trainRoute`)

どちらも `legs: [RouteLegInput!]` を受け取り、乗換経路全体を通した値を
返します。`legs` には、`connectedRoutes` の各区間の `trainTypes` から選んだ
種別の `groupId` と、その区間の `fromStation.id`・`toStation.id` を渡します。
経路 ID は存在しないので、クライアントが経路を区間の並びとして渡します。

選んだ種別が、区間の乗車駅・降車駅とは別の路線の駅に停車することが
あります (たとえば乗降駅は中央線快速の三鷹だが、選んだ各駅停車は中央・
総武線の三鷹に停車する、など)。そのため、系統に含まれない乗降駅は、同じ
駅グループの駅で代用します。`station_cd` が一致する駅があればそれを使い、
同じ駅グループの候補が複数ある場合は、区間が最も短くなる組み合わせを選び
ます。直通系統は、接続駅に同じ駅グループの駅を 2 行持つためです (例:
宇都宮線の上野と上野東京ラインの上野)。

```graphql
input RouteLegInput { lineGroupId: Int!  fromStationId: Int!  toStationId: Int! }
```

- `estimateArrivalTimes`: 各区間を指定された系統だけで推定し (両駅に停車
  する別の系統は使いません)、出発駅からの累積時間でつないだ 1 本の経路を
  返します (系統をまたぐので `id` は空です)。乗換駅は、前の区間の降車駅と
  次の区間の乗車駅の 2 行になります。乗車駅の行には、「徒歩 3 分後に到着し、
  乗換先の種別の待ち時間が経ってから出発する」値が入ります。この見込みは、
  `connectedRoutes` の並べ替えに使うもの (徒歩 3 分と種別ごとの待ち時間) と
  同じです。
- `trainRoute`: 区間ごとの走行区間を順につなげます。区間ごとに別の列車
  なので、各区間の最初の駅の `distanceFromPrevious` は 0 になり、通過駅が
  あるか (優等種別の速度を使うか) も区間ごとに判定します。

`trainRoute` は、区間の値をどのモデルで出すかを `model: TrainRouteModel` で
選べます。

- `Legacy` (省略時): 追加した時点 (#1568) のモデルです。最高速度と加減速は
  `dto::simulation::resolve_speed_profile` が決め、到着・出発の見込み
  (`arrivalCumulativeMinutes` / `departureCumulativeMinutes`) は `null` です。
  配布済みの MobileApp のオートモードがこの値で走るので、値を変えません。速度の較正は、
  到着時間推定の較正を求め直す前の表を `domain/legacy_speed_table.rs` に凍結して
  使います。
- `Estimated`: 到着時間推定 (`arrival_estimation`) のモデルで、MobileApp の
  オートモードと GPX の生成が使います。返す駅列に推定を掛け、停車・通過、最高速度、
  加減速を推定が使った値に置き換えて、到着・出発の見込みを入れます。見込みは、
  同じ区間の `estimateArrivalTimes` と同じ値です (`legs` を渡したときは、同じ
  `legs` を渡した `estimateArrivalTimes` と同じ値)。バスの駅を含む経路は推定の
  モデルの対象外なので、`Legacy` と同じ値を返します。

2 つのモデルは、加減速、運転余裕率、停車時間、較正テーブル、駅間の距離が違い
ます。`Estimated` は、線路の長さ (`connections`) がある駅間ではそれを走行距離に
使い、無い駅間だけ直線距離 × 迂回係数で見積もり、その距離で求め直した較正
(`speed_table` / `segment_speed_table`) を使います。`estimateArrivalTimes` も同じ
計算です。乗換経路探索 (`connectedRoutes`) も同じ距離と較正で評価します。
`Legacy` の値で台形の速度プロファイルを作って走らせると、
`estimateArrivalTimes` より短い時間で走り切ります (#1709)。所要時間を推定に
合わせたいクライアントは、`Estimated` の見込みを使います。

区間の切り出しには両者で同じ関数を使い、環状線では継ぎ目をまたぐ短いほうの
弧を選ぶので、両者の駅の並びは一致します (`lineGroupId` を指定した
`trainRoute` は、従来どおり格納順で切り出します)。次のいずれかに当てはまる
場合はエラーになります。

- 区間がつながっていない (前の区間の降車駅と次の区間の乗車駅が、別の
  駅グループにある)
- 区間の数が 6 (`MAX_RIDES`。`connectedRoutes` が返しうる最大の乗車回数) を
  超える
- 両端の駅が `fromStationId` / `toStationId` と一致しない
- `viaLineIds`・`directionId`・`lineGroupId` と同時に指定されている

### 所要時間のベンチマーク (`travel_times/`)

到着時間推定 (`estimateArrivalTimes` と `trainRoute` の `Estimated`) の所要時間を、実際の列車の所要時間と比べる基準を
`travel_times/cases.csv` に置いています。速度の較正テーブルや一般則は、1 つの路線に合わせて変えると、同じ
規則を使うほかの路線の推定も変わります。変更の前後で全体の誤差を測るための仕組み
です。

- `cargo test -p stationapi-worker` (`src/travel_times.rs`) は、基準ごとの「実際の
  典型的な所要時間からのずれ」を `travel_times/baseline.csv` の記録と比べ、悪くなる
  と失敗します。記録は本番と同じ生成データで作るので、比べるのは `generated/` で
  動くときだけです。
  CI では `build_worker.yml` が生成データを作ってから走らせます。
- `make travel-time-report` は、生成データで動く Worker に問い合わせて全件の誤差を
  出します。推定の規則や較正を変える PR には、変更前と変更後のレポートを載せます。

基準の決め方と記録の更新方法は `travel_times/README.md` にあります。


### 行き先の検索 (`stationsByName`)

`stationsByName` に `fromStationGroupId` を指定すると、その駅から行ける駅だけに
絞り込みます。返すのは次の駅です。

- 出発駅と系統を共有する駅 (片方向の指定があれば、その向きに乗車できる駅)
- どちらかが系統を持たない場合は、同じ路線の駅
- 乗り換えれば、その駅の路線の列車で到着できる鉄道駅

3 つ目は、「`viaLineId` にその駅の路線を指定して `connectedRoutes` を呼ぶと
経路が返る駅」と一致させています。これらの駅は出発駅と系統を共有しないので
`line_group_cd` は空、`hasTrainTypes` は偽になり、直通で行ける駅と区別
できます。

判定には、`connectedRoutes` と同じ系統から作った**所要時間を持たない網**
(`stationapi/src/domain/route_topology.rs` の `RouteTopology`) を使います。
停車駅と運転方向が分かればよいので、`Station` の組み立ても
所要時間の推定もせずに索引から直接構築でき、構築時間は約 20ms (所要時間
つきの網の約 1/10) です。`RouteNetwork` も内部に同じ網を持っており、系統の
整形 (`trim_pattern`) と駅の選び方 (`line_group_rows`) を共有しています。
両者が一致することは、実データを使ったテストで確認しています。

判定では、乗車 6 本以内の範囲で系統を幅優先探索します (1 回あたり数 ms)。
片方向の系統は運転順に並べ、乗車駅より先を調べます。別の乗換でさらに手前から
乗れるようになった場合は、未確認の区間だけを追加で調べます。
ただし `connectedRoutes` の探索は、目的地の駅グループで途中下車して乗り継ぐ
経路を作りません。そのため単純な幅優先探索では、「支線の分岐駅に、いったん
支線へ出てから戻ってきて到着する」経路まで数えてしまいます (箕面線で
石橋阪大前に着く場合など)。

網の構築時に駅と系統からなる二部グラフをたどり、関節点と、片方向の系統を
含む連結成分を求めます。双方向の系統だけの成分では関節点を再確認します。
片方向の系統がある成分では、無向グラフで迂回できても実際には逆走になる場合が
あるため、関節点以外も確認します。到達済みの駅に停まる全系統の着路線が
指定路線なら、最初の到着で条件を満たします。それ以外は目的駅での乗換を
禁止して幅優先探索をやり直し、指定路線で到着できるか確認します。

導入時には、実データの 3 つの出発駅についてそれぞれ 1,500 駅を突き合わせ、
`connectedRoutes` の探索結果と食い違いがないことを確認しました。
当時の網の構築後の応答時間 (100 件で 2〜4ms) は片方向の系統を導入する前の値です。

### 計算量

通常系統と通過路線が一つの系統の走査は O(n)、通過路線が複数の系統は O(n²) です。
各走査を乗車回数ぶん行います。旧実装
(列車種別と降車駅のすべての組み合わせを、乗換回数の分だけ列挙する深さ制限
つきの BFS) との比較は次のとおりです (ネイティブの release ビルド、
`data/*.csv` を使用)。

| 区間 | 旧実装 | 新実装 (探索のみ) |
|---|---|---|
| 東京 → 渋谷 | 370ms | 11〜13ms |
| 三鷹 → 中目黒 | 173ms (0 件) | 13〜18ms |
| 大宮 → 新大阪 | 349ms | 31〜36ms |
| 仙台 → 博多 | 693ms | 14〜20ms |

時刻表、運転間隔、駅グループをまたぐ徒歩連絡のデータがないため、待ち時間は
種別から見積もった値です。
季節運行の臨時列車も、通常の系統と同じように扱います。

---

## GraphQL とスキーマ一致の担保

クライアントとの互換性を保つため、エンドポイントはサブドメインのルートで
クエリを受け付けます。

| パス | 内容 |
|---|---|
| `POST /` | クエリの実行 |
| `GET /` | GraphiQL |
| `GET /__schema` | SDL (CI が取得して突き合わせる) |
| `GET /__health` | 索引の件数 |
| `GET /__ping` | データに触れない疎通確認 |

`async-graphql` はコードファーストなので、Rust の型を変更すると SDL も
変わります。クライアントを壊す変更に気付けるよう、`schema/public.graphql` を
正として `scripts/compare_schema.py` で突き合わせ、差分があれば CI を失敗
させます。型とフィールドは集合として比較し、enum は順序も含めて比較します。

スキーマを意図的に変更するときは、このファイルも更新します。その差分が、
そのままクライアントへの影響範囲になります。

実装上の注意:

- `async-graphql` は既定で enum の値を SCREAMING_SNAKE_CASE にする。公開
  スキーマは PascalCase なので、`rename_items` で合わせている
- PascalCase に変換すると `JR` が `Jr` になるため、この値だけは `name` を
  明示している
- `Station` と `StationNested` のように、構造が同じで名前だけが違う型は、
  SDL を合わせるためにマクロで両方を定義している。Nested 型は互いに参照
  し合うので、`Box` で間接参照にしないと無限サイズの型になる

---

## 命名規則

同じ「駅」を表す型が、層ごとに 3 つあります。

| 種別 | 場所 | 目的 | 特徴 |
|---|---|---|---|
| **Record** | `src/index.rs` | 埋め込み CSV の 1 行 | 検索に必要な列だけを持つ軽量な構造体 |
| **Entity** | `stationapi/src/domain/entity/` | ドメインモデル | ネスト構造、多言語対応、約 65 フィールド |
| **Model** | `stationapi/src/model.rs` | API が返す値 | 列挙型を `i32` のまま保持する |

### Record 構造体

```rust
// src/index.rs
pub struct StationRecord {
    pub station_cd: i32,
    pub station_g_cd: i32,
    pub name: String,
    // 検索に使う列だけを持つ。レスポンス用の Station は必要になった時点で組み立てる
}
```

名前による検索はリクエストのたびに全件走査するので、索引には `Station`
エンティティ (65 フィールド) を持たせず、レスポンスを生成するときにだけ
組み立てます。ローマ字名の小文字版のように、比較のたびに計算するとコストが
かかる値は、索引の構築時に計算して持っておきます。

### Entity 構造体

```rust
// stationapi/src/domain/entity/station.rs
pub struct Station {
    pub station_cd: i32,
    pub line: Option<Box<Line>>,
    pub lines: Vec<Line>,
    pub station_numbers: Vec<StationNumber>,
    // ...
}
```

- ビジネス上の意味を反映した型 (`StopCondition` 列挙型など) を使う
- 多言語の名称: `station_name_r` (ローマ字)、`station_name_zh`、`station_name_ko`

### 変換フロー

```txt
generated/*.csv
    ↓  起動時に一度だけパース
Record (StationRecord)
    ↓  to_entity(): 路線の属性を埋める
Entity (Station)
    ↓  UseCase 層でネストしたデータを付与
Enriched Entity
    ↓  DTO 変換: IPA / TTS セグメントを生成
Model (model::Station)
    ↓  From による変換
GraphQL 型
```

---

## データフロー

### 典型的なリクエストの流れ

```txt
[Client]
    │
    ▼ POST / (GraphQL)
┌──────────────────────────────────────────────┐
│ Presentation (src/graphql/query.rs)           │
│  └─ Query::station()                          │
└──────────────────────────────────────────────┘
    │
    ▼ QueryUseCase のメソッド呼び出し
┌──────────────────────────────────────────────┐
│ UseCase (use_case/interactor/query.rs)        │
│  ├─ QueryInteractor::find_station_by_id()     │
│  └─ update_station_vec_with_attributes()      │
│      ├─ 同じ駅グループの駅を一括取得            │
│      ├─ 路線を一括取得                          │
│      ├─ 近傍のバス停を一括取得                  │
│      ├─ 事業者を一括取得                        │
│      └─ 列車種別を一括取得                      │
└──────────────────────────────────────────────┘
    │
    ▼ repository トレイト経由
┌──────────────────────────────────────────────┐
│ Index (src/repository.rs, src/index.rs)       │
│  └─ MemStationRepository::find_by_id()        │
│      └─ HashMap 参照                          │
└──────────────────────────────────────────────┘
    │
    ▼ Record → Entity 変換
    ▼ Entity → Model 変換 (use_case/dto/)
    ▼ Model → GraphQL 型
[Client]
```

一括取得は N+1 問題を避けるためのもので、データベースを使っていた頃から
変えていません。インメモリであっても、駅ごとに索引を引き直すより、一度に
まとめて集めるほうが素直な実装になります。

### エラーの伝播

```txt
DomainError
    ↓ ? 演算子 (From トレイト)
UseCaseError
    ↓ ? 演算子 (Display を実装した型を受け取る async-graphql の汎用 From 実装)
async_graphql::Error
    ↓
GraphQL の errors フィールド
```

repository の実装がないメソッドは、空の結果ではなく `DomainError` を返す
方針です (現在は、`StationRepository::get_route_network` の既定実装がこれに
あたります)。黙って空の結果を返すと正常な応答に見えてしまい、実装漏れに
気付けないためです。移行時には、実際にこの方針のおかげで実装漏れを 1 件
検出できました。

---

## ディレクトリ構造

```txt
.
├── Cargo.toml            # stationapi-worker (wasm32 専用) + workspace
├── wrangler.jsonc        # staging / production の設定
├── build.rs              # CSV を OUT_DIR に配置し、sst.bin と connections.bin を生成
├── src/                  # Worker 本体
│   ├── lib.rs            # エンドポイント
│   ├── index.rs          # 埋め込みデータのパースと索引
│   ├── repository.rs     # repository トレイトの実装
│   └── graphql/          # GraphQL の型とリゾルバ
│       ├── query.rs      # 18 クエリ
│       ├── types.rs      # オブジェクト型
│       ├── enums.rs      # 列挙型
│       └── scalar.rs     # UInt32 スカラー
│
├── schema/
│   └── public.graphql    # 公開スキーマの正本 (CI で突き合わせる)
│
├── stationapi/           # ドメインとユースケース (Worker と preprocessor で共有)
│   └── src/
│       ├── domain/
│       │   ├── entity/           # Station / Line / TrainType / Company ...
│       │   ├── repository/       # 抽象インターフェース
│       │   ├── arrival_estimation.rs
│       │   ├── legacy_speed_table.rs # 元の較正 (trainRoute の Legacy が使う)
│       │   ├── route_search.rs       # 乗換経路探索 (RAPTOR)
│       │   ├── route_topology.rs     # 所要時間を持たない系統網 (stationsByName の到達判定)
│       │   ├── segment_speed_table.rs
│       │   ├── speed_table.rs
│       │   ├── ipa.rs
│       │   ├── romaji.rs
│       │   └── normalize.rs
│       ├── use_case/
│       │   ├── interactor/query.rs   # QueryInteractor
│       │   ├── traits/query.rs       # QueryUseCase トレイト
│       │   └── dto/                  # Entity → Model 変換
│       └── model.rs                  # API が返す値の型
│
├── preprocessor/         # generated/*.csv を生成するビルド時ツール
│   └── src/
│       ├── rail.rs       # data/*.csv の読み込みと各駅停車の系統生成
│       ├── gtfs/         # GTFS / ODPT の取得・解析・統合
│       ├── track/        # 国土数値情報からの駅間の線路の長さ
│       ├── codes.rs      # バス用コードの生成
│       ├── table.rs      # 出力テーブルの表現
│       └── emit.rs       # CSV の書き出し
│
├── data_validator/       # data/*.csv の整合性チェック
├── data/                 # 鉄道の正本データ (CSV) と GTFS・N02 の展開先
├── generated/            # preprocessor の出力 (git 管理外)
├── scripts/              # データ整備とスキーマ比較のスクリプト
└── tools/                # IPA カバレッジの監査
```

---

## 運用

### 環境の使い分け

他の Worker に合わせて、env を省略したときは staging にデプロイされるように
しています。

```bash
make deploy             # wrangler deploy --env=""         -> stationapi-stg
make deploy-production  # wrangler deploy --env production -> stationapi
```

wrangler 4 は、複数の環境が定義されている状態で `--env` を省略すると警告を
出します。そのため、staging にデプロイするときも `--env=""` を明示しています。

### 注意点

- **データを更新するたびに再デプロイが必要。** WASM とバスのファイルをまとめて更新する
- **custom domain は二重に登録できない。** ドメインを別の Worker に移すときは、
  先に元の Worker から外してデプロイしておく必要がある
- **`generated/` は git 管理外。** クローンした直後には存在しないので、
  `make data` で生成する。存在しないまま `worker-build` を実行すると
  `data/*.csv` にフォールバックし、各駅停車の系統とバスが欠けた状態で
  ビルドされる (警告は出る)

---

## 関連ドキュメント

- [Cloudflare Workers 移行の記録](./cloudflare-workers-migration.md)
- [技術負債分析レポート](./technical_debt.md)
- [近傍バス停検索機能](./nearby-bus-stops.md)
- [乗換経路探索 (RAPTOR) の設計](./route-search.md)
- [データ貢献ガイドライン](../data/README.md)

### 名古屋市SRT

名古屋市住宅都市局が公開するSRTのGTFSを、ODPTの `date=current` で取得します。[公式データセット](https://ckan.odpt.org/dataset/nagoya_housing_city_planning_bureau_nagoya_srt_all_lines)
名駅－栄ルートと名駅－名城ルートはバスとして登録します。
`nagoya_srt:` の接頭辞を使い、事業者コード256（名古屋市SRT）に割り当てます。
GTFSの任意列の省略や列順の違いに対応するため、列名で読み込みます。
停留所の翻訳と路線の英語名は `translations.txt` を使います。
SRTの便区分（通常便など）は行先に使わず、循環便は路線名、その他は終点を使います。
運行日と出発時刻は既存のバス取込と同様に判定しません。

### 名古屋市バス

名古屋市交通局の[市バスGTFS-JP（2026年3月28日改正）](https://data.bodik.jp/dataset/231002_7109030000_bus-gtfs-jp/resource/125a1d12-7df6-489c-abde-911856e05d1b)を取り込みます。
`nagoya_city_bus:` の接頭辞を使い、事業者コード257（名古屋市バス）に割り当てます。
`shape_id` が空なので `jp_pattern_id` で運行パターンを区別します。
運行曜日も追加運行日も無い便は取り込みから外します。
同じ系統・停留所のポールは、座標を保持したまま `stationTrainTypes` の候補をまとめます。
GTFS の `platform_code` は停留所名と別に保持し、GraphQL の `Station.platformCode` と `StationNested.platformCode` で返します。
親停留所にコードがない場合は、同じ系統で使う子停留所のコードがすべて一致するときに引き継ぎます。
検索時の運行日や出発時刻は判定しません。

### 北海道中央バス

[HODAの北海道中央バスGTFS](https://ckan.hoda.jp/dataset/gtfs-data/resource/dbadfccc-670e-49b9-be77-c3f346ee3160)を取り込みます。
`hokkaido_chuo:` の接頭辞を使い、事業者コード258、都道府県コード1に割り当てます。
`shape_id` が空の便は `stop_sequence` 順の停留所ID列から運行パターンを作ります。
同じ停留所を異なる順番で回る便を区別するため、このフィードでは停留所の集合によるパターンの統合を行いません。

### 北海道高速バス

[HODAの高速バスGTFS](https://ckan.hoda.jp/dataset/gtfs-data/resource/ccfd2358-c804-4cfe-b4fe-278c3f035c64)を、一般路線と別の `hokkaido_express:` 名前空間に取り込みます。
`routes.txt` の `agency_id` で路線の事業者を決め、北海道中央バスは一般路線と同じ事業者コード258を使います。
同じ路線に複数の事業者が共同運行で関わる場合も、配布データの路線と事業者の組をそのまま使います。
未登録の `agency_id` がある場合はこのフィードの読み込みを失敗させ、デプロイ時に欠損を検出します。
停留所の都道府県コードは1とし、一般路線と同様に停車順から運行パターンを作ります。

### じょうてつバス

[HODAのじょうてつバスGTFS](https://ckan.hoda.jp/dataset/gtfs-data/resource/fef98fef-6fe2-472f-bde3-9d4f0a509a4a)を `jotetsu:` 名前空間に取り込みます。
事業者コード267、都道府県コード1を使い、停車順から運行パターンを作ります。

### 千代田区「風ぐるま」

[日立自動車交通の公開GTFS](https://ckan.odpt.org/dataset/hitachi_automobile_transportation_chiyoda_alllines)を `ward_chiyoda:` 名前空間に取り込み、事業者コード268を使います。
同じ `shape_id` に停車順の異なる便が含まれるため、運行パターンは便ごとの停車順から作ります。

### 文京区「Bーぐる」

[配布元のGTFS](https://ckan.odpt.org/dataset/hitachi_automobile_transportation_all_lines)を `ward_tokyo_bunkyo:` 名前空間に取り込み、風ぐるまと同じ事業者コード268を使います。
運行パターンは配布元の `shape_id` で区別します。

### 小田急バス

[小田急バスのODPT GTFS](https://ckan.odpt.org/dataset/odakyu_bus_aii_lines)を `west_odakyu:` 名前空間に取り込み、事業者コード269を使います。
取得には既存の `ODPT_ACCESS_TOKEN` を使い、運行パターンは便ごとの停車順から作ります。

### 西東京バス

[西東京バスのODPT GTFS](https://ckan.odpt.org/dataset/nishi_tokyo_bus_nt_bus)を `west_tokyo_nishi:` 名前空間に取り込み、事業者コード270を使います。
取得には既存の `ODPT_ACCESS_TOKEN` を使い、運行パターンは便ごとの停車順から作ります。

[2026年12月13日に運行終了した奥12の直通](https://www.nisitokyobus.co.jp/info/32966.html)が旧版に残る場合に備え、西東京バスの奥12のうち、両端が奥多摩駅と小菅の湯の便だけを取り込み時に除外します。同じ路線IDで異なる区間を走る便や、奥09・奥10、小菅村営バスは残します。この除外ですべての便がなくなった場合だけ、対応する路線も除外します。

### 港区「ちぃばす」

[配布元のGTFS](https://bus.fujikyu.co.jp/rosen/gtfs/)を `ward_minato:` 名前空間に取り込み、事業者コード271を使います。
同じ停車順に異なる線形IDが付く便があるため、便ごとの停車順を運行パターンのキーにします。

### 登録GTFSの取得順と取り込み順

前処理は登録ファイルを名前順に並べ、最大4件ずつ事業者別のキャッシュへ取得・展開します。同じ組の取得完了順にかかわらず、正規化・検証・事業者登録・路線の追加はファイル名順に実行します。取得失敗は該当フィードの警告になり、デプロイ時の欠損検査で検出されます。
