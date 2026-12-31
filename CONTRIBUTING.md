# Contributing to StationAPI

StationAPIへのコントリビュートに興味を持っていただきありがとうございます！

## はじめに

StationAPIは日本の鉄道駅・バス停の情報を提供する GraphQL API です。Cloudflare Workers 上で動きます。
コード・データの両面でコントリビューションを歓迎しています。

## 開発環境のセットアップ

### 必要なツール

- **Rust** (stable toolchain): `rustup default stable`
- **wasm32 ターゲット**: `rustup target add wasm32-unknown-unknown`
- **worker-build**: `cargo install worker-build --locked`
- **wrangler** (ローカル実行・デプロイ用): `npm i -g wrangler`

データベースは不要です。データは `generated/*.csv` としてビルド時に WASM へ埋め込みます。

### ローカルでの起動

```bash
# 1. Worker が読むデータを作る (data/*.csv と GTFS から組み立てる)
make data

# 2. Worker をビルドしてローカルで動かす
make build
make dev        # http://127.0.0.1:8787
```

`generated/` が無いまま `make build` すると `data/*.csv` にフォールバックします。
その場合は各駅停車の生成系統とバスのデータが欠けた状態になります (警告が出ます)。

バスの一部フィードは `ODPT_ACCESS_TOKEN` を必要とします。設定が無い場合は
トークン不要な都営バスだけが取り込まれます。鉄道だけで十分なときは
`DISABLE_BUS_FEATURE=true make data` としてください。

## コントリビューションの流れ

### 1. Issueの確認・作成

- すべてのPRで、同じ件のIssueへの紐づけを必須とします。ドキュメント・依存更新・リリースのPRも対象です。
- PR作成前に、問題・変更目的・対象機能を手掛かりに既存Issueを検索し、本文を確認してください。同じ件があれば、他リポジトリのIssueも含めて再利用します。
- 該当Issueがない場合は、目的・対応範囲・完了条件を記載してPR作成前に起票し、`@TinyKitten` にアサインしてください。

### 2. ブランチの作成

以下の命名規則に従ってブランチを作成してください：

| 種類 | プレフィックス | 例 |
|------|------------|-----|
| 新機能 | `feature/` | `feature/add-route-sort` |
| バグ修正 | `fix/` | `fix/station-query-error` |
| データ変更 | `data/` | `data/update-numbering` |
| 雑務 | `chore/` | `chore/update-deps` |
| リリース | `release/` | `release/v1.2.0` |

### 3. 変更の実装

#### コード変更の場合

- Rustの標準的なコーディング規約に従ってください
- 新しいクエリを追加する場合は [AGENTS.md](AGENTS.md) のアーキテクチャパターンを参照してください
- 公開スキーマを変える場合は `schema/public.graphql` も更新してください。
  CI が Worker の SDL と突き合わせ、差分があれば失敗します

#### データ変更の場合

- データの構造については [data/README.md](data/README.md) を参照してください
- CSVファイルは `data/` ディレクトリに `N!table.csv` の命名規則で配置されています
- データバリデーションは `cargo run -p data_validator` で実行できます

### 4. コミット前のチェック

コミットする前に以下のチェックを必ず実行してください：

```bash
make fmt      # フォーマットチェック
make clippy   # Lint (wasm32 ターゲットを含む)
make test     # テスト
```

### 5. Pull Requestの作成

ドラフトを含むすべてのPRで、提出前にコーディングエージェントにローカルの作業ツリーでベースブランチとの全差分をレビューしてもらってください。レビュー前に提出対象の変更をコミットし、`git status --porcelain --untracked-files=all` の出力が空であることを確認してください。レビュー直前に `base` を実際の PR のベースブランチ名に設定し、次のコマンドで全差分を確認してください。

```bash
base=dev  # PR のベースブランチ名
head_sha=$(git rev-parse HEAD) &&
  git fetch origin "+refs/heads/${base}:refs/remotes/origin/${base}" &&
  git diff "refs/remotes/origin/${base}...${head_sha}"
```

`...` は更新したベースとの merge-base から対象 SHA までの差分を示します。指摘を修正した場合はコミットし、新しい SHA で同じ手順を繰り返してください。レビューが通ったら、PR本文に確認内容と指摘への対応を記載してください。

本文には次の形式の行を1つ入れます。各欄にはレビュー時に控えた完全なコミットSHA、実際のベースブランチ名、レビューしたエージェント名を記入してください。

```text
Local-Agent-Review: PASS <対象コミットのSHA> <ベースブランチ名> by <エージェント名>
```

追加のコミットをプッシュした場合やベースブランチを変更した場合は、再レビューして本文の記録を更新してください。詳細は [AGENTS.md の「プルリクエスト提出前のローカルレビュー」](AGENTS.md#プルリクエスト提出前のローカルレビュー) を参照してください。

- `dev` ブランチに向けてPRを作成してください
- PRテンプレートに従って説明を記入してください
- 「関連Issue」節に必ずIssueを記載してください。完了する場合は `Closes #123`、部分対応は `Refs #123` を使います。他リポジトリの場合は `TrainLCD/Repository#123` 形式で指定します。
- Issueの実在と対応範囲を確認してください。チャットでの依頼でも空欄・「なし」は認めません。リリースPRは含まれる変更のIssueを再利用でき、未完了のIssueは閉じません。

## データコントリビューション

鉄道データの修正・追加は特に歓迎しています。詳細は [data/README.md](data/README.md) を参照してください。

## 質問・相談

- [Discord コミュニティ](https://discord.gg/tsemdME9Nz)で質問やディスカッションができます
- Issueでの質問も歓迎しています

## ライセンス

コントリビューションは本プロジェクトのライセンスに従います。
