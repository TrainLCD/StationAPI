# StationAPI の作業規約

上限は 32,768 バイト（`wc -c AGENTS.md` で確認）。詳細は `docs/` に書き、各節からリンクする。

## 設計・課題の起票・実装に先立つ調査

設計提案、課題の起草・改訂、アプリケーションコードの編集に先立ち調査を終える。目的、現状と根拠、依存関係、影響範囲、検証計画をタスクに記録する。設計案・課題には関連結果、プルリクエスト（PR）には全記録を転記する。

1. **根拠を確認する。** 仕様・実装・テスト・導入コミット・PR・課題から入出力、選択条件、判断理由を調べる。前提を検証し、項目・イベント・API・部品の新設時は既存情報からの算出や再利用・拡張で満たせない要件と根拠を示す。
2. **利用先まで追う。** リポジトリをまたぎ生成元から保存・取得・集計、間接参照、共有状態、画面表示・外部作用まで追い、意味・型・単位・記録時点・欠測の扱いを照合する。キャッシュのキーと順序、先読みと都度取得、操作後・再試行・失敗時も調べる。似た画面や API も個別に追い、一箇所の参照だけで未使用と判断しない。
3. **変更と維持を分ける。** クライアント、レポート、テストへの影響を調べ、正常・境界・空・欠測・失敗の各挙動に根拠と具体的な検証方法を対応づける。調べられる事実は自分で確認し、意図が曖昧なら根拠と選択肢を示して該当部分の実装前に質問する。独立した調査は続ける。

<!-- startsida:begin -->
<!-- startsida:sha256 a5c58ffcf5748e2d073992998e8ace26eb065f82a2e4e3c1d3b48b69d06c4b8c -->
仕様と実装の差や例外処理の理由を確認し、仮説に反する事例も探します。検索結果だけで機能の有無を判断せず、前提が不明な場合や崩れた場合は、その前提に依存する提案・起票・実装を止めて再調査します。

Issue や PR の Assignee は、利用者や対象リポジトリから別の指定がない限り、`@TinyKitten` とします。
<!-- startsida:end -->

### 不具合修正時に既存の挙動を守る手順

- 既存コードや AI 作成の課題・PR・文書・レビューだけで承認済みとみなさず、指摘を依頼と実際の挙動に照らす。範囲外は別途提案し、変更が必要なら前後の具体例と影響を示して実装前に承認を得る。承認済みの範囲は再確認しない。
- **欠損を除外で隠さない。** 依頼外の ID、`null`、除外・絞り込み、検索座標・範囲、順序、優先順位、代替処理、エラー時の挙動を保つ。
- 回帰テストと維持する挙動の検証を行う。対象を削ったり期待値を緩めたりしない。期待値を変えたら承認済みの変更との対応を説明する。

## Git によるバージョン管理

- 分岐前に必ず `git fetch origin "+refs/heads/dev:refs/remotes/origin/dev"` を実行する。通常は `git switch -c feature/<作業内容> origin/dev` で分岐する。PR は `dev` 宛て。`master` はリリース専用。`develop` は作成・使用しない。
- リモート追跡参照は取得元と更新先を明示する。Actions でも同じ参照を使い、ブランチ・命名・PR 手順は [CONTRIBUTING.md](CONTRIBUTING.md) とそろえる。
- コミット前に `git status` を確認する。追跡済みは `git add -u`、新規はパスを明示し、`git add -A` と `git add .` は禁止。コミット例は `git commit -m "日本語の単文"`。
- プッシュ済みの履歴を書き換える前（amend、rebase、force-with-lease など）は必ずユーザーに確認する。
- 一時コミットを優先し、退避時は `git stash push -u -m "<識別名>"` と `git stash apply <コミットのSHA>` を使い、`git stash pop` 単独は避ける。

## リポジトリの構成

- Worker（ルートの `stationapi-worker`）は `src/lib.rs` が入口。`src/graphql/` に型・リゾルバー、`src/repository.rs` にリポジトリ実装、`src/index.rs` に索引を置く。
- `stationapi/src/` の `domain/` にエンティティ・リポジトリ定義・正規化、`use_case/` にクエリの定義（`traits/query.rs`）と実装（`interactor/query.rs`）を置く。`use_case/dto/` で IPA・TTS の区切りを組み立て、`model.rs` の応答型に変換する。
- `preprocessor/` が正本の `data/*.csv`、GTFS、東急 ODPT JSON、国土交通省の鉄道データ（N02）から `generated/*.csv` を作る。`build.rs` は生成版（なければ正本）を使う。
- [WASM に埋め込む表と索引](docs/architecture.md#インメモリ索引)は直接借用する。駅のレコード形式は `src/station_data.rs` で共有し、座標は `f64`、駅・グループ・路線 ID 別の行索引は同一キー内の入力順を保つ。
- 鉄道データと停留所索引は WASM に埋め込む。バスの停留所列・種別を版管理した Static Assets（`BUS_ASSETS`）に置くのは全系統が路線内で完結する場合だけ。路線をまたぐ系統があれば関係路線の全系統を埋め込む。

## 起動とデプロイ

1. [開発環境](CONTRIBUTING.md#開発環境のセットアップ)は Rust 安定版、`wasm32-unknown-unknown`、`worker-build`、Wrangler。コマンド一覧は `make help`。
2. Git 管理外の `.env.local` から前処理用の `ODPT_ACCESS_TOKEN`、[PTD-HS 用](data/gtfs-feeds/README.md)の `PTD_HS_ACCESS_KEY` を環境に設定する。鉄道のみなら `DISABLE_BUS_FEATURE=true`。
3. `make data && make build && make dev` で `http://127.0.0.1:8787` に起動する。`GET /__ping` はデータ不要、`/__health` は索引規模、`/` は GraphiQL、`/__schema` は SDL を返す。

展開済み `data/*-GTFS/`、ODPT JSON（7 日間）、`data/N02-25/` は再利用する。N02 取得失敗時は前処理を失敗させる。線路長なしで公開すると全件の `trackDistanceFromPrevious` が `null` になる。

### デプロイと認証

ビルド、GTFS アーカイブ、認証情報、デプロイ、ドメインの変更前に [Worker のデプロイ手順](docs/worker-deployment.md)を読む。環境は固定し、手動実行もブランチを制限する。`WRANGLER_VERSION` は統一する。

- `wrangler.jsonc` の検証環境は `dev`（`make deploy`）、本番は `master`（`make deploy-production`）限定。`build_worker.yml` に環境を設定しない。
- 共通ビルド前に `actions/checkout`（`persist-credentials: false`）を実行。デプロイ時は `fail-on-missing-bus-feeds: true` 必須。データ変更時は WASM とバス用静的ファイルを一緒に再ビルド・デプロイする。
- PTD-HS はリポジトリシークレットで固定 HUB に POST し、事業者・版別にキャッシュする。デプロイ時は GPG 共通鍵で暗号化した Actions キャッシュを再利用する。
- `auto_fix_from_feedback.yml` は Claude Code Action の OIDC と GitHub App トークンの交換に `id-token: write` が必要。GitHub 提供の OIDC 環境変数はシークレットに追加しない。`ANTHROPIC_API_KEY` と `ISSUES_REPO_TOKEN` は必要。

## GraphQL クエリの概要

クエリ・索引・データ処理の変更前に [GraphQL クエリとデータ処理](docs/graphql-and-data.md)の該当箇所を読む。リゾルバー、ユースケース、リポジトリ、索引、DTO、応答項目、既知のクライアントまで追い、鉄道・バス両経路と停留所グループ、候補上限、距離条件を確認する。

- [項目選択](docs/graphql-and-data.md#graphql-field-selection)はルートごとに行う。入れ子の DTO・表示情報は選択した子項目に絞り、採否・順序・計算に必要な検索と検証は残す。GraphQL 以外は既定で全取得。依存変更時は限定取得と全取得の結果を比較する。
- `busDataLicenses` は、ダウンロードキャッシュに依存せず、`src/pack_bus_licenses.rs` が有効な登録から生成する静的な表を参照する。出典には公開用の `source` を使い、判明した利用規約の URL は `terms` に追加する。表の変更時は `cargo test -p stationapi-worker bus_licenses` を実行する。
- `QueryInteractor` 変更時は会社・種別・路線記号の付加と `update_station_vec_with_attributes`、`build_route_tree_map` なども確認する。
- [座標検索](docs/graphql-and-data.md#coordinate-lookups)は空間グリッドを使い、交通種別省略時は鉄道優先、同距離は駅 ID 順。[近隣バス](docs/nearby-bus-stops.md)は路線別に停留所を記録するため一律 50 件で打ち切らない。座標・距離条件、同一グループからの路線追加、候補順で最初に一致した停留所の割り当てを保つ。
- `trainRoute` は情報付加前に停車駅の範囲を切り出す。既定は `Legacy`、鉄道の `Estimated` は `estimateArrivalTimes` と一致させる。
- `routeTypes` と `connectedRoutes.legs.trainTypes` は、停車パターンの重複を除く前に、駅の格納順に対する運転方向と発着駅での乗降可否を確認する。時刻表が必要な系統も乗降可能な区間では手動選択を維持する。`manual_direction` は自動探索の対象外で片方向運転を確認した系統に限る。[手動候補の乗降制約](docs/route-service-audit.md#手動候補の乗降制約)を参照する。
- 公開仕様は `src/graphql/` と `schema/public.graphql` を同時更新し、値の構造変更時は `stationapi/src/model.rs` と DTO も更新する。CI は `/__schema` との差分で失敗する。
- 実装速度より品質・実行性能を優先し、反復走査 O(n×m) を索引で O(n+m) にできるか検討する。

### メモリ通知とリクエストの照合

受信時にサーバーで UUID v4 を生成し `stationapi.start <uuid>`、GraphQL POST 本文を読む前に `stationapi.graphql <uuid> unknown`、操作の解析後にスキーマ項目だけのラベルを出力する。Functions の通知は `InvocationId` があればログ照合に使う。欠落・切り詰めで ID がなくても時刻だけで同時リクエストを特定しない。

## データ管理

- [CSV](data/README.md) は依存順に `N!table.csv` と命名し、番号順に読む。`#` 始まりの列は無視する。列変更時は `preprocessor/src/rail.rs` の `*_COLUMNS` も更新し、生成 CSV の列順をそろえる。`src/index.rs` は列名、`build.rs` は位置で読む。
- 直通の接続駅は種別ごとに同じ `station_g_cd` の全路線の `station_cd` を `5!station_station_types.csv` に登録し、両側を確認する（岐阜「ひだ」は `1141601` と `1150239`）。方向・路線固有の種別で片側を明示的に除く場合のみ例外。
- [線路長](docs/graphql-and-data.md#track-distances)は N02 の形状・駅座標で自動算出が誤る場合だけ `8!connections.csv` の駅対（方向不問）と `distance`（m）で上書きし、出典を PR に記す。
- `data_validator` は駅・種別 ID、接続駅の実在、距離の非負性、駅対の重複、`3!stations.csv` の駅順（`ORDER BY e_sort, station_cd`）を検証する。相互参照・順序依存の追加時は検証も拡張し、不正なら直ちにパニックで停止する。
- [登録 GTFS](data/gtfs-feeds/README.md) の版別補正は更新時に配信元の時刻表と再照合する。中鉄バス・岡電バス・九州産交バスの[年末の例外](docs/graphql-and-data.md#gtfs-bus-integration)は指定 ID の便定義が欠ける間に限る。復旧した ID も、例外と無関係な参照エラーも検証する。
- [運行制限](docs/route-service-audit.md)は一次資料で確認し、調整用 GTFS 標本や便名だけで推測しない。`data/route_service_rules.csv` に正式な `type_name`、`reason`、`checked_on`、`source` を記録し、名称と ID を照合する。共用種別 ID の制限は該当路線グループに限る。片方向の `service_direction` は駅の格納順と運転方向を確認した単一種別の非環状系統（同じ駅グループの非隣接の再訪なし）だけに指定し、手動候補・自動探索・到達判定を両方向で検証する。

## テストと品質管理

| 対象 | 実行・確認事項 |
| --- | --- |
| コミット前 | `make fmt && make clippy` を実行し新規警告を解消する。Clippy と `make check` はネイティブ・wasm32 両方が対象。 |
| テスト | `make test` でネイティブ全クレートと Worker（グリッドと全件走査の比較を含む）を検証する。C-758 と伊勢崎市「あおぞら」の GraphQL テストは `build_worker.yml` で GTFS データ生成後に `--ignored` を付けて別途実行し、必要な路線が欠けていれば失敗させる。 |
| CSV 変更 | 必ず `cargo run -p data_validator` を実行し、結果を PR に記す。英語名・ローマ字変更時は `make ipa-audit` で未解決語と名称例を確認し、必要に応じ辞書を拡張する。 |
| 速度表・一般規則・推定パラメーター | [所要時間の評価](travel_times/README.md)に従い、生成済みデータで `make travel-time-report` の変更前後の報告書を添付する。個別路線の精度を守り、意図した変更後は基準値を再生成する。 |
| `Query` 追加 | `.claude/skills/benchmark-gql/queries.json` に事例を追加し、既存の変数は変えない。 |

[性能測定](benchmarks/README.md)の `make bench` は本番に数百件送信するため通常の検査に含めない。[測定手順](.claude/skills/benchmark-gql/SKILL.md)に従い、実行別ヘッダーと `cf-ray` で利用者の通信を除く。CPU 時間には `workers_tail (read)` が必要。

## 開発とプルリクエストの規則

- PR は `gh` で下書きにせず作成する。[テンプレート](.github/pull_request_template.md)の各節・チェックリストを省略・置換しない。
- 全 PR に実行コマンド・結果・未検証範囲・対象外の理由を記す。予定と実績、自動テストと実画面・稼働環境の確認を区別し、未確認の挙動や修正を断定しない。
- 性能変更時は前後の計算量とクエリ実行計画への影響を記す。リクエスト数・転送量の削減と実測応答時間を区別し、未計測の高速化を約束しない。
- 手順・環境要件・記載した挙動の変更、テーブル・エンドポイント・機能フラグの追加時は本書と関連文書を同じ PR で更新する。データ処理・スキーマ変更時は `docs/` に設計を追記し README の参照も更新する。

### 関連する課題の指定

1. 文書・依存更新・リリース・カナリアを含む全 PR で `関連Issue` に同じ作業の課題を 1 件以上記す。他手順の `related_issue` が任意でも空欄・コメントのみ・「なし」は不可。
2. PR 作成前に問題・期待動作・機能で他リポジトリも検索し、候補の本文を読んで該当課題を再利用する。リリース・カナリアは含まれる変更の課題を使える。なければ目的・範囲・完了条件を明記して起票する。
3. 同期を含む全経路で課題名は問題・望む結果・調査対象、PR 名は変更内容と書き分ける。PR 名を流用せず、本文の敬体や語尾だけで判断しない。指定タイトルは維持する。
4. 公開・更新前に実在・対応範囲・残作業を確認する。完了時のみ `Closes #123`、部分対応・継続は `Refs #123`。他リポジトリは `TrainLCD/Repository#123` 形式。

## プルリクエスト提出前のローカルレビュー

全 PR（ドラフト・自動作成含む）の提出前にコーディングエージェントがローカルで全差分をレビューする。自動実行できなければ担当者が手配する。テスト・GitHub レビューも別途行う。

提出分をコミットし、`git status --porcelain --untracked-files=all` が空であることを確認する。レビュー直前に実際のベースを指定する。

```bash
base=dev  # PR のベースブランチ名
head_sha=$(git rev-parse HEAD) &&
  git fetch origin "+refs/heads/${base}:refs/remotes/origin/${base}" &&
  git diff "refs/remotes/origin/${base}...${head_sha}"
```

分岐・定数・絞り込みごとに必要性を確認し、依頼外の挙動変更を除く。修正コミット・追加プッシュ・ベース変更のたびに再レビューし、本文の比較表・検証結果・レビュー記録を更新する。

本文に確認内容と指摘への対応を記す。次の行を一つ添え、山括弧ごと実値に置き換える。SHA は省略しない。

```text
Local-Agent-Review: PASS <対象コミットのSHA> <ベースブランチ名> by <エージェント名>
```
