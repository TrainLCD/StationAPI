# StationAPI の作業規約

このファイルはプロジェクト指示の上限である 32,768 バイト以内に収める。詳細は `docs/` に書き、該当する節からリンクする。`wc -c AGENTS.md` で容量を確認する。

## リポジトリの構成

- `src/` は Worker 本体（`stationapi-worker`、wasm32 専用）。`lib.rs` にエンドポイント、`graphql/` に async-graphql の型とリゾルバーを置く。`index.rs` で埋め込み CSV を読み込み、メモリ上に索引を作る。`repository.rs` で索引を使ってリポジトリのトレイトを実装する。全座標検索で使う空間グリッドも `index.rs` にある。[座標検索](docs/graphql-and-data.md#coordinate-lookups)を参照する。
- `schema/public.graphql` は公開スキーマ。CI で Worker のスキーマ定義（SDL）との差分があればビルドに失敗する。
- `build.rs` で `generated/*.csv`（なければ `data/*.csv`）を `OUT_DIR` に配置し、`station_station_types` と `connections` を固定長バイナリに変換する。ビルド時に駅の行、停留所の共通属性、駅の文字列と、駅 ID・駅グループ ID・路線 ID の各順に並べた行索引を格納する。キーが同じなら入力順を保つ。Worker では WASM モジュールから直接これらの表を借用する。共通のレコード形式は `src/station_data.rs` で管理し、入力順と f64 の座標を保つ。
- `wrangler.jsonc` に検証環境と本番環境のデプロイ設定を置く。
- `stationapi/src/domain/` にエンティティとリポジトリの抽象定義を置く。`repository/` では `async_trait` を使ってインターフェースを定義し、`normalize.rs` では検索用の文字列を正規化する。
- `stationapi/src/use_case/` にアプリケーションの処理を置く。`traits/query.rs` で定めた `QueryUseCase` を `interactor/query.rs` で実装する。`dto/` でエンティティを `model` の型に変換し、IPA と音声合成（TTS）の区切りを組み立てる。
- `stationapi/src/model.rs` に API の戻り値を定義し、エンティティと GraphQL の型を仲介する。
- `preprocessor/` はビルド時に `data/*.csv`、GTFS、東急の ODPT JSON、国土交通省の鉄道データ（N02）から `generated/*.csv` を作る CLI。N02 の用途は[線路長](docs/graphql-and-data.md#track-distances)を参照する。
- `data/` の CSV を正本とし、`N!table.csv` の形式で命名する。詳細は `data/README.md` に従う。
- `data_validator/` はファイル間の制約を検証する CLI（`cargo run -p data_validator`）。
- `Makefile` のターゲットは `make help` で一覧を確認できる。

ワークスペース直下のパッケージは Worker で、`stationapi`、`preprocessor`、`data_validator` はネイティブ向けのメンバーである。`make check` と `make clippy` では対象別に型検査と静的検査を行う。

## 開発環境とツール

- Rust の安定版（`rustup default stable`）と WASM 向けのターゲット（`rustup target add wasm32-unknown-unknown`）を使う。
- Worker のビルドと実行には `worker-build`（`cargo install worker-build --locked`）と `wrangler` が必要となる。
- 鉄道データと停留所の検索索引は WASM に埋め込む。全運行系統が路線内で完結するバス路線に限り、停留所列と種別を版管理した Workers Static Assets に置く。複数路線にまたがる系統が一つでもあれば、関係する各路線の全系統を埋め込む。リポジトリでは内部の `BUS_ASSETS` バインディングを通じ、指定された路線や系統のページを読み込む。
- 環境変数は次の用途に使う。
  - `ODPT_ACCESS_TOKEN` は `preprocessor` 専用の ODPT 利用者キー。西武バス・京王バスの GTFS、東急バスの JSON、東急が運行する大田区・品川区・目黒区のコミュニティバスの GTFS など、認証が必要なデータの取得に使う。
  - `PTD_HS_ACCESS_KEY` は認証が必要な PTD-HS の静的 GTFS 用のリポジトリシークレット。前処理で固定の HUB 接続先に POST し、登録した事業者と版ごとにキャッシュする。デプロイ時には GPG の共通鍵で暗号化した Actions のキャッシュから登録済みの版を再利用する。`data/gtfs-feeds/README.md` を参照する。
  - `DISABLE_BUS_FEATURE` を `true` にすると鉄道データだけを生成する。
- ローカルの秘密情報は Git の管理外の `.env.local` に保存し、`make data` の前に環境変数に設定する。
- `make data` では国土数値情報の鉄道データ（N02、約 13 MB、トークン不要）も取得し、線路の GeoJSON を Git 管理外の `data/N02-25/` に保存する。線路長なしで公開すると全件の `trackDistanceFromPrevious` が `null` になる。バスデータと異なり、N02 の取得に失敗したら `preprocessor` を失敗させる。

## 起動とデプロイ

### ローカル開発

1. `make data` で `data/*.csv`、GTFS、東急の ODPT JSON、N02 から `generated/*.csv` を作る。`data/*-GTFS/` に展開済みのデータは再利用する。ODPT JSON は 7 日間、N02 は `data/N02-25/` がある間は再利用する。
2. `make build` で Worker をコンパイルし、`make dev` で `http://127.0.0.1:8787` に起動する。
3. `GET /__ping` ではデータに触れずに応答する。`GET /__health` で索引の規模、`GET /` で GraphiQL、`GET /__schema` で SDL を確認できる。

### デプロイ

ビルド、GTFS アーカイブの扱い、認証情報、デプロイ、ドメインを変更する前に [Worker のデプロイ手順](docs/worker-deployment.md)を読む。

- 検証環境（`make deploy`）には `dev` から、本番環境（`make deploy-production`）には `master` からのみデプロイする。環境はワークフローごとに固定し、手動実行時もジョブの対象ブランチを制限する。`build_worker.yml` には環境を設定しない。
- 共通の `.github/actions/build-worker` の前に `persist-credentials: false` を指定して `actions/checkout` を実行する。Makefile、両デプロイ手順、アクションの既定値で `WRANGLER_VERSION` をそろえる。
- デプロイ時は `fail-on-missing-bus-feeds: true` を必ず指定する。データ変更時は WASM モジュールとバス用の静的ファイルを一緒に再ビルドしてデプロイする。

## データ管理

- 登録済みのバスデータは[登録と正規化の手順](data/gtfs-feeds/README.md)に従う。版ごとの補正は更新時に配信元の時刻表と再照合する。
- CSV は `1!`、`2!` など先頭の数字順に読み込む。追加時はファイル間の依存関係を保てる番号を選ぶ。
- CSV の列を変更したら `preprocessor/src/rail.rs` の列定義（`*_COLUMNS`）も更新する。`src/index.rs` では列名、`build.rs` では位置で読むため、`generated/*.csv` の列順をそろえる。
- 列名が `#` で始まる列は注記として読み飛ばす。
- 中鉄バスと九州産交バスの[年末 GTFS の例外](docs/graphql-and-data.md#gtfs-bus-integration)は、記載した ID の便定義が欠けている期間だけ適用する。復旧した ID と無関係の参照エラーの検証は続ける。
- **直通運転の接続駅**では、直通する種別ごとに、同じ `station_g_cd` でも路線別の全 `station_cd` を `5!station_station_types.csv` に登録する。方向や路線固有の運行を種別で明示し、片側を除外する場合だけ例外とする。片方を省くとアプリで一方の路線からしか選べない。例えば岐阜駅の「ひだ」には高山本線（`1141601`）と東海道本線（`1150239`）の両方が必要となる。直通パターンの追加・変更時は両側を確認する。
- **線路長の手動補正**は `8!connections.csv` で行う。`preprocessor` で N02 から全隣接駅間の線路長を算出する。N02 の形状や駅の座標により誤る場合だけ、`station_cd1`、`station_cd2`、メートル単位の `distance` を方向不問で指定して上書きし、PR に補正値の出典を記す。
- `data_validator` で `5!station_station_types.csv` の駅・種別 ID の有効性と、`8!connections.csv` の駅の実在、距離の非負性、駅対の重複がないことを確認する。`3!stations.csv` では `ORDER BY e_sort, station_cd` で必要な駅順を保てるかも調べる。例えば都営大江戸線の都庁前の行順を誤ると、エラーが出ずに到着予測から駅が抜ける。相互参照や順序依存を追加したら検証を拡張し、不正なデータがあれば直ちにパニックで停止する。

## フィードバックからの自動修正に使う認証

`.github/workflows/auto_fix_from_feedback.yml` で `id-token: write` を付与する。Claude Code Action で GitHub 発行の OIDC トークンを要求し、GitHub App トークンと交換するために使う。OIDC 要求用の環境変数は GitHub が提供するため、リポジトリのシークレットに追加しない。`ANTHROPIC_API_KEY` と `ISSUES_REPO_TOKEN` は引き続き必要となる。

## テストと品質管理

- **テスト**では `make test` で全ネイティブクレートの単体テストと `cargo test -p stationapi-worker` を実行する。Worker の稼働環境は Workers に限るが、`src/index.rs` はメモリ内で完結するためネイティブでもビルド・実行できる。グリッド検索と全件走査の差分検査も外部サービスなしで実行できる。C-758 の GraphQL 回帰テストは `build_worker.yml` で生成済み GTFS データを使って別途実行し、バス路線がなければ失敗させる。
- **型検査**は `make check` でネイティブと wasm32 に分けて行う。Worker はホスト向けにもコンパイルできる。
- **整形と静的検査**のため、コミット前に `make fmt` と `make clippy` を実行する。後者は wasm32 も対象とする。既存の `#![allow]` に該当しない新しい Clippy の警告は解消する。
- **スキーマの検証**では GraphQL の型を変えると SDL も変わるため、同じ変更で `schema/public.graphql` を更新する。CI では稼働中の Worker の `/__schema` と比較し、差分があれば失敗させる。差分がそのままクライアントへの影響範囲となる。
- **データ検証**では CSV 変更時に必ず `cargo run -p data_validator` を実行し、結果を PR に記載する。
- **IPA の網羅性**は CSV の英語名やローマ字表記を変えたときに `make ipa-audit` で調べる。`data/2!lines.csv`、`data/3!stations.csv`、`data/4!types.csv` を読み取るだけで、検証を失敗させない。未解決の語と名称例を確認し、必要に応じて IPA 辞書を拡張する。

### 所要時間の評価

`travel_times/cases.csv` には路線グループと停車パターンが同じ平日昼間の列車の実所要時間を、範囲と代表値（中央値）に分けて分単位で記録する。外れ値の列車が一本あると範囲内のずれを見落とすため、代表値も使う。

`cargo test -p stationapi-worker`（`src/travel_times.rs`）では、代表値とのずれが `travel_times/baseline.csv` より 1 パーセントポイントを超えて拡大した事例が一つでもある場合、平均が悪化した場合、記録済みの事例を推定できなくなった場合に失敗させる。必要な線路長と路線グループは `generated/` にだけあるため、埋め込んだときだけ比較する。`build_worker.yml` ではデータ生成後に実行する。`data/*.csv` では表を出力するだけである。

`make travel-time-report` では生成済みデータでビルドした Worker に対して全事例を測定する。`TRAVEL_TIME_API` の既定の接続先はローカルの `make dev` である。速度表、速度の一般規則、推定パラメーターの変更時は前後の報告書を添付する。全体の精度のために個別路線の精度を犠牲にしない。意図した変更の後は `make data` に続けて `TRAVEL_TIMES_UPDATE_BASELINE=1 cargo test -p stationapi-worker travel_times` で基準値を再生成する。値は公開 GTFS かメンテナから取得し、公開 GTFS は README の出典欄に明記する。

### エンドポイントの性能測定

`make bench` または `python3 .claude/skills/benchmark-gql/bench.py` で `Query` の全項目を本番（`gql.trainlcd.app`、`stationapi`）と検証環境（`gql-stg.trainlcd.app`、`stationapi-stg`）で実行し、`benchmarks/` に Markdown の報告書を出力する。両環境に同じデータを埋め込むため、実装差による性能への影響を `dev` から `master` へのリリース前に調べられる。

クライアントの応答時間に加え、`wrangler tail --format json` から Worker の `cpuTime` を読み、`cf-ray` でリクエストと照合する。実行ごとのリクエストヘッダーでログを絞り、本番の利用者の通信を標本から除く。CPU 時間の取得には `workers_tail (read)` 権限が必要で、本番に数百件のリクエストを送るため通常の検査には含めない。`Query` に項目を追加したら `.claude/skills/benchmark-gql/queries.json` に事例を追加する。毎回比較できるよう既存事例の変数は変更しない。

## GraphQL クエリの概要

クエリ、索引、データ処理を変更する前に [GraphQL クエリとデータ処理](docs/graphql-and-data.md)の該当箇所を読む。項目選択、検索順位、到達可能性、種別、経路、GTFS 取り込み、翻訳、線路長、音声合成を扱う。

- ルート項目ごとに取得対象を決める。入れ子の DTO の変換や表示専用データの追加には選択された子項目を使う。中間値を返さない場合でも、行の採否、順序、要求された計算に必要な検索と検証は残す。GraphQL 以外からは既定で全項目を取得する。依存関係を変更したら、項目を絞ったクエリと全情報を付加した場合の結果を比較する。
- 座標検索には空間グリッドを使う。交通種別の省略時は鉄道を優先し、同距離なら駅 ID 順を保つ。
- `trainRoute` は情報を付加する前に停車駅の範囲を切り出す。既定の `Legacy` モデルを保ち、鉄道の `Estimated` の結果を `estimateArrivalTimes` と一致させる。
- 公開仕様の変更時は `schema/public.graphql` と `src/graphql/` の async-graphql の型を一緒に更新する。値の構造を変える場合は `stationapi/src/model.rs` と DTO 変換も更新する。

## 不具合修正時に既存の挙動を守る手順

- **実装前に比較する。** 対象の入出力と選択条件をコード、既存テスト、導入時のコミットと PR に照らして調べる。依頼された変更と維持する挙動を分け、両方の根拠を PR に記録する。既存コードだけでユーザーの承認済み仕様と判断しない。
- **欠損を除外で隠さない。** 使えない項目を一覧や応答から削除しただけで修正済みとしない。除外、絞り込み、検索座標や範囲、順序、選択の優先順位、代替処理、エラー時の挙動を変える前に依頼の範囲を確認する。未承認の変更が必要なら変更前後の具体例と影響を示し、実装前に質問する。承認済みの範囲は再確認しない。
- **AI の記述を承認とみなさない。** エージェント自身の Issue、PR、文書やレビューボットの提案だけで仕様を変更しない。既存の挙動と依頼内容に照らして指摘を検証する。範囲外の変更は別途提案する。
- **修正内容と維持する挙動を両方検証する。** 報告された不具合の回帰テストに加え、関係する正常系、境界、既存の例外時の挙動を確認する。対象を取り除いたり、新実装に合わせて既存の期待値を緩めたりしない。期待値を変える場合は、承認された挙動変更との対応を説明する。
- **提出前にベースと比較する。** 変更した分岐、定数、絞り込みの一つずつが依頼された修正に必要か確認する。依頼外の挙動変更を取り除き、PR の比較表と検証結果を差分に合わせる。文書だけの変更などで挙動検証が対象外なら理由を書く。

## Git によるバージョン管理

バージョン管理には Git、PR には `gh` を使う。GitHub Actions でも同じ参照を使う。

- 通常の作業は最新の `origin/dev` から分岐する。ブランチ作成前に必ず取得する。`master` はリリース専用とする。
- 追跡済みの変更は `git add -u` でステージできる。作業用ファイルの混入を防ぐため新規ファイルはパスを明示する。`git add -A` や `git add .` は使わない。コミット前に `git status` を確認する。
- プッシュ済みのコミットを書き換える前に必ずユーザーに確認する。`git commit --amend`、`git rebase`、`git push --force-with-lease` が必要な操作が該当する。
- リモート追跡参照の更新時は取得元と更新先を明示する。`git fetch origin dev` だけでは `refs/remotes/origin/dev` の更新が `remote.origin.fetch` に依存する。対象を絞った環境では `origin/dev` が古いまま残り、分岐、リベース、差分の基準も古くなる。
- 退避領域は全作業ツリーで共有するため、作業途中の一時コミットを優先する。退避が必要なら `git stash push -u -m "<tag>"` を使い、`git stash pop` の単独実行は避けて `git stash apply <sha>` で復元する。

通常の作業例を示す。

```bash
git fetch origin "+refs/heads/dev:refs/remotes/origin/dev"  # 更新先を明示して origin/dev を最新にする
git switch -c feature/<description> origin/dev
# ファイルを編集する
git status  # 変更内容を確認する
git add -u  # 新規ファイルは別途パスを指定して追加する
git commit -m "日本語の単文"
git push -u origin feature/<description>
```

この規約と `.claude/skills/create-pr` で使うコマンドを示す。

| 目的 | コマンド |
| --- | --- |
| リポジトリのルート | `git rev-parse --show-toplevel` |
| 作業ツリーの状態 | `git status --short` |
| 現在のブランチ | `git rev-parse --abbrev-ref HEAD` |
| ブランチのコミット件名 | `git log --pretty=%s origin/dev..origin/<branch>` |
| ベースからの変更ファイル | `git diff --name-only origin/dev..origin/<branch>` |
| 最新の `dev` へのリベース | `git fetch origin "+refs/heads/dev:refs/remotes/origin/dev" && git rebase origin/dev` |

外部の開発者向けの `CONTRIBUTING.md` と、ベースブランチ、命名規則、PR の手順を一致させる。

## 開発と PR の規則

- Git-flow の `develop` に相当するブランチは `dev` とする。通常は最新の `origin/dev` から `feature/<description>` を作り、`dev` 宛てに PR を出す。`develop` というブランチを作ったり提出先にしたりしない。コマンドは「Git によるバージョン管理」を参照する。
- PR の作成時は必ず `@TinyKitten` に割り当て、下書きにせずレビュー可能な状態で提出する。`.github/pull_request_template.md` の各節とチェックリストを省略・置換しない。
- 実装速度よりコードの品質と実行性能を優先する。計算量を意識し、O(n×m) の線形走査をハッシュマップなどで O(n+m) の索引検索にできないか検討する。実行環境（アイソレート）の起動ごとに索引を再構築し、リクエストごとに参照するため、全件走査の繰り返しを避ける。性能に関わる変更では前後の計算量とクエリ実行計画への影響を PR に記す。
- すべての PR に `make fmt && make clippy && make test` など実行したコマンドと結果を記す。
- データ処理やスキーマの更新時には `docs/` に設計の説明を追加し、README の参照も更新する。
- `QueryInteractor` の変更時は会社、種別、路線記号の付加処理を確認する。`update_station_vec_with_attributes` と `build_route_tree_map` などの補助メソッドも再確認する。
- テーブル、エンドポイント、機能フラグの追加時にはこの文書と関連する手引きも更新する。

運行規則の根拠として `data/route_service_rules.csv` に正式な `type_name`、`reason`、`checked_on`、`source` を記録する。数値 ID の誤記で無関係の便を除外しないよう、検証時に名称と ID を照合する。運行制限は一次資料で確認し、共用の種別 ID は該当の路線グループに限定する。`docs/route-service-audit.md` を参照する。調整専用の GTFS 標本や便名だけで運行の有無を推測しない。

### 関連 Issue の紐づけ

- すべての PR で、同じ作業を扱う Issue を `関連Issue` 欄に少なくとも 1 件記載する。文書、依存関係の更新、リリース、カナリアの PR も対象とする。
- PR の作成前に、問題、求める挙動、対象の機能を手がかりに既存の Issue を検索し、候補の本文を読む。他リポジトリも含め、同じ作業を扱う Issue があれば再利用する。番号を得るためだけに重複して起票しない。
- 該当する Issue がなければ、PR の作成前に起票する。問題または目的、対応範囲、完了条件を記載し、`@TinyKitten` に割り当てる。
- **Issue と PR でタイトルの役割を分ける。** Issue では問題、望む結果、調査対象を簡潔に表す。例は `方面表示が欠落する`、`バス路線一覧の方面表示の復元`、`路線と運行系統の対応関係の調査`。PR では `方面表示を復元します` のように変更内容を示す。PR の変更宣言を Issue に流用せず、本文の敬体の規則をタイトルに機械的に適用しない。語尾だけで判断せず、明示されたタイトルは維持する。PR 作成、リリース、同期を含むすべての起票経路で守る。
- PR で完了する場合は `Closes #123`、部分対応や開いたままにする参照には `Refs #123` を使う。他リポジトリなら `Closes TrainLCD/Repository#123` または `Refs TrainLCD/Repository#123` とする。閉じる指定をする前に残作業を確認する。
- 公開・更新前に、参照する Issue の実在と PR との対応を確認する。空欄やテンプレートのコメントだけで残さない。チャットでの依頼を理由に「なし」と書かない。
- PR 作成手順で `related_issue` が任意でも、空欄を許す手順があっても、この規則を優先する。リリースやカナリアでは変更に含まれる Issue を再利用できる。要件を満たすために未完了の Issue を閉じない。

## 保守

作業手順、環境要件、文書に記載した挙動が変わったら、同じ PR で `AGENTS.md` と `docs/` の関連文書を更新する。

### 近隣バス路線の候補数

近隣の停留所は路線ごとに記録するため、候補を一律 50 件で打ち切らない。検索座標、距離条件、同一停留所グループからの路線追加、候補順で最初に一致した停留所の割り当てを維持する。

### メモリ通知とリクエストの照合

StationAPI ではリクエストの受信時にサーバーで UUID v4 を生成し、`stationapi.start <uuid>` を出力する。GraphQL の POST では本文を読む前に `stationapi.graphql <uuid> unknown` を出力し、選択した操作の解析後にスキーマの項目に限定したラベルを出力する。Functions のメモリ通知の Webhook に任意項目 `InvocationId` があれば、送信元のログを探す際に使う。ログの欠落や切り詰めにより通知に ID がない場合がある。時刻だけで同時実行中のリクエストを特定しない。

## 設計・Issue 起票・実装前の調査

- **提案の前に調査を終える。** 設計案や Issue の下書き、既存 Issue の改訂、アプリケーションコードの編集には同じ調査基準を適用する。仕様、実装、テストを読み、コミット、PR、Issue から過去の判断の理由を調べる。依頼の目的、現状と根拠、依存関係、影響範囲、具体的な検証計画をタスク内に記録する。設計案や Issue には関連する調査結果を、PR には調査記録全体を転記する。調査を実装時やレビュー時に先送りしない。
- **リポジトリをまたいで調べる。** データを渡す側と受け取る側の両方を調べ、利用先での保存、取得、集計、利用方法を追う。項目の意味、型、単位、記録時点、欠測時の扱いを照合する。既存のクライアント、レポート、テストへの影響を確認する。
- **新設する理由を示す。** すでにあるもの、既存の情報から算出できるもの、新しいデータや処理が必要なものを区別する。項目、イベント、API、コンポーネントを新設する前に、既存の仕組みの再利用や拡張を検討する。満たせない要件と根拠を示し、追加が必要な理由を説明する。設計判断を左右する前提は、提案や Issue に含める前に確かめる。
- **データの流れを最後まで追う。** 生成元から呼び出し元、間接的な利用先、共有状態、キャッシュを経て、画面表示や外部への作用に至るまでを調べる。キャッシュのキーと順序、先読みと必要時の取得の違い、利用者の操作後や再試行・失敗時の挙動を確認する。ある箇所でプロパティを渡していない、または参照が一つ使われていないだけで、データが未使用だと判断しない。似た画面や API でも依存関係を確かめるまでは別々に追う。
- **影響範囲と検証方法を先に決める。** 正常時、境界値、空データ、欠測、失敗時について、変更する挙動と維持する挙動を分ける。維持する挙動ごとに、具体的なテストや確認方法を対応づける。性能については、リクエスト数や転送量の削減と実測した応答時間を区別する。未計測の高速化を約束しない。
- **重要な不明点を解消してから作業する。** リポジトリや連携先で調べられる事実は自分で確認する。意図が曖昧な場合は根拠と具体的な選択肢を示し、回答に依存する実装に入る前に質問する。並行して進められる調査は続ける。エージェントが書いた Issue やレビューの提案だけで挙動の変更が承認されたとみなさない。
- **承認済みの仕様を守る。** 項目を除外してデータの欠落を隠さない。フィルター、検索条件、順序、選択の優先順位、代替処理、エラー時の挙動を無断で変えない。新しい実装を通すために既存テストの条件を緩めない。同じ範囲の承認は再度求めない。
- **根拠を正確に報告する。** 検証予定と実施済みの結果を分け、自動テストと実際の画面や稼働中のサービスでの確認を区別する。該当する処理を確認するまで「挙動に変更なし」「データは未使用」「修正を確認済み」と断定しない。検証できなかった範囲は PR に記載する。

この API では GraphQL のリゾルバーからユースケース、リポジトリ、索引、DTO を経て、応答項目と既知のクライアントでの利用箇所まで追う。鉄道・バスの両経路と停留所グループ、候補数の上限、距離条件を併せて調べる。承認された修正範囲外の ID、順序、null の扱いを保つ。

## PR 提出前のローカルレビュー

すべての PR で、提出前にコーディングエージェントがローカルの作業ツリーでベースブランチとの全差分をレビューする。人・ボット・エージェントによる提出、ドラフト、依存更新、リリース・カナリアも対象とする。自動作成元で実行できない場合は、担当者がローカルレビューを手配する。

レビュー前に提出対象の変更をコミットし、`git status --porcelain --untracked-files=all` の出力が空であることを確認する。レビュー直前に `base` を実際の PR のベースブランチ名に設定し、次のコマンドで全差分を確認する。

```bash
base=dev  # PR のベースブランチ名
head_sha=$(git rev-parse HEAD) &&
  git fetch origin "+refs/heads/${base}:refs/remotes/origin/${base}" &&
  git diff "refs/remotes/origin/${base}...${head_sha}"
```

`...` は更新したベースとの共通祖先から対象 SHA までの差分を示す。指摘を修正した場合はコミットし、新しい SHA で同じ手順を繰り返す。新しいコミットをプッシュした場合やベースブランチを変更した場合は再レビューし、本文の記録を更新する。テストや GitHub 上のレビューは別途、既存の要件に従う。

PR 本文には確認内容と指摘への対応を記載し、次の形式の行を1つ添える。SHA はレビュー時に控えた完全な値を使い、プレースホルダーは実際の値に置き換える。

```text
Local-Agent-Review: PASS <head SHA> <base branch> by <agent name>
```
