# StationAPI Repository Guidelines

Keep this file within the 32,768-byte project instruction budget. Put detailed explanations in `docs/` and link them from the relevant section here. Check the size with `wc -c AGENTS.md`.

## Project Layout
- `src/` – The Worker itself (`stationapi-worker`, wasm32 only). `lib.rs` holds the endpoints, `index.rs` parses the embedded CSVs into in-memory indexes, `repository.rs` implements the repository traits against those indexes, and `graphql/` holds the async-graphql types and resolvers. `index.rs` also holds the spatial grid used by every coordinate lookup — see [Coordinate lookups](docs/graphql-and-data.md#coordinate-lookups).
- `schema/public.graphql` – The published GraphQL schema. CI diffs the Worker's SDL against this file, so an unintended change fails the build.
- `build.rs` – Stages `generated/*.csv` (falling back to `data/*.csv`) into `OUT_DIR` and pre-converts `station_station_types` and `connections` into fixed-width binaries. Station rows, shared stop attributes, station strings, and row indexes ordered by station ID, station group ID, and line ID are packed at build time. Equal keys retain input order. The Worker borrows these tables directly from the WASM module. Keep the shared record layout in `src/station_data.rs` and preserve the input order and f64 coordinates.
- `wrangler.jsonc` – Staging and production deployment settings.
- `stationapi/src/domain/` – Entity definitions and repository abstractions. `repository/` provides `async_trait`-based interfaces, and `normalize.rs` contains text normalization for search.
- `stationapi/src/use_case/` – Application logic. `interactor/query.rs` implements the `QueryUseCase` contract defined in `traits/query.rs`; `dto/` converts entities into `model` types (this is where IPA and TTS segments are built).
- `stationapi/src/model.rs` – The values the API returns; the layer between entities and GraphQL types.
- `preprocessor/` – Build-time CLI that assembles `generated/*.csv` from `data/*.csv`, the GTFS feeds, the Tokyu ODPT JSON, and the MLIT railway data (N02, for track lengths — see [Track distances](docs/graphql-and-data.md#track-distances)).
- `data/` – Canonical CSV datasets. Files follow the `N!table.csv` naming scheme. Detailed instructions are in `data/README.md`.
- `data_validator/` – CLI that verifies cross-file constraints (`cargo run -p data_validator`).
- `Makefile` – Convenience targets (`make help` lists them all).

The Worker is the workspace root package. `stationapi`, `preprocessor`, and `data_validator` are native workspace members, so type-checking and linting are split by target (see `make check` / `make clippy`).

## Tooling and Environment
- Rust: Use the stable toolchain (`rustup default stable`) plus the wasm target (`rustup target add wasm32-unknown-unknown`).
- `worker-build` (`cargo install worker-build --locked`) and `wrangler` are needed to build and run the Worker.
- Rail data and stop search indexes are embedded in WASM. A bus line uses versioned Workers Static Assets for its stop sequences and service types only if all its service groups stay on that line. If any group spans multiple lines, every group on each participating line stays embedded. The repository loads asset pages for the requested lines or service groups through the internal BUS_ASSETS binding.
- Environment variables:
  - `ODPT_ACCESS_TOKEN` – ODPT consumer key used to download authenticated data such as Seibu Bus GTFS, Keio Bus GTFS, Tokyu Bus JSON, and the Tokyu-operated Ota, Shinagawa, and Meguro community bus GTFS feeds. Only used by `preprocessor`.
  - `PTD_HS_ACCESS_KEY` – repository secret for authenticated PTD-HS static GTFS. The preprocessor posts to the fixed HUB endpoint and caches each registered agency/version separately. Deploy builds reuse registered PTD-HS editions via a symmetric GPG-encrypted Actions cache. See `data/gtfs-feeds/README.md`.
  - `DISABLE_BUS_FEATURE` – set to `true` to build rail-only data.
- Keep local secrets in `.env.local` (git-ignored) and export them before running `make data`.
- `make data` also downloads the MLIT National Land Numerical Information railway data (N02, about 13 MB, no token) and caches its track GeoJSON under `data/N02-25/` (git-ignored). Unlike a bus feed, a failed download fails `preprocessor` — silently shipping data without track lengths would turn every `trackDistanceFromPrevious` into `null`.

## Running and Deploying
- **Local development**
  1. `make data` builds `generated/*.csv` from `data/*.csv`, the GTFS feeds, the Tokyu ODPT JSON, and N02. Feeds already extracted under `data/*-GTFS/` are reused; the ODPT JSON is cached for seven days; N02 is reused while `data/N02-25/` exists.
  2. `make build` compiles the Worker, `make dev` serves it on `http://127.0.0.1:8787`.
  3. `GET /__ping` answers without touching the data, `GET /__health` reports index sizes, `GET /` serves GraphiQL, and `GET /__schema` returns the SDL.
- **Deploying** – Read the [Worker deployment guide](docs/worker-deployment.md) before changing builds, GTFS archive handling, credentials, deployments, or domains.
  - Only `dev` deploys to staging (`make deploy`) and only `master` to production (`make deploy-production`). Hard-code each workflow's environment, pin its job to its branch even for manual runs, and keep `build_worker.yml` environment-free.
  - Use `actions/checkout` with `persist-credentials: false` before the shared `.github/actions/build-worker` action. Keep `WRANGLER_VERSION` aligned in the Makefile, both deploy workflows, and the action default.
  - Deploys must set `fail-on-missing-bus-feeds: true`. Rebuild and deploy the Wasm module and bus assets together for data changes.

## Data Management
- For registered bus feeds, follow the [registration and normalization notes](data/gtfs-feeds/README.md). Recheck any edition-specific corrections against the publisher’s timetable on refresh.
- CSV load order depends on the numeric prefix (`1!`, `2!`, ...). When adding datasets, choose a prefix that preserves cross-file dependencies.
- Column sets live in `preprocessor/src/rail.rs` (`*_COLUMNS`). Update them alongside any CSV column change; `generated/*.csv` must keep the same column order because `src/index.rs` reads it by name and `build.rs` by position.
- Columns whose name starts with `#` are notes and are not loaded.
- The [year-end GTFS exceptions](docs/graphql-and-data.md#gtfs-bus-integration) for Chutetsu and Kyushu Sanko apply only to the listed IDs while their trip definitions are absent. Keep validation for restored IDs and for unrelated reference errors.
- **Through-service junction stations** – When a train type runs through a station where its lines connect, add a `5!station_station_types.csv` row for every line-specific `station_cd` at that station, even when those rows share one `station_g_cd`. The only exception is when the train type explicitly identifies a direction or line-specific operation that excludes one side. Omitting either ID makes the train type selectable from only one line in the app. For example, Hida at Gifu must include both the Takayama Main Line station (`1141601`) and the Tokaido Main Line station (`1150239`). Audit both sides whenever adding or editing a through-service pattern.
- **`8!connections.csv` holds hand corrections to track lengths.** `preprocessor` computes the length between every pair of adjacent rail stations from N02; a row here (`station_cd1`, `station_cd2`, `distance` in meters, either direction) overrides the computed value. Use it only where N02's geometry or a station's coordinates make the computed value wrong, and cite the source of the corrected value in the pull request.
- `data_validator` currently verifies that `5!station_station_types.csv` references valid station and type IDs, that `8!connections.csv` references valid stations with non-negative distances and no duplicate pair, and that order-sensitive station sequences in `3!stations.csv` stay intact under `ORDER BY e_sort, station_cd` (e.g. the Toei Oedo Line's Tochomae rows, whose misordering silently drops the station from ETA estimation). Extend the validator when new cross-references or order-sensitive spots are introduced and keep the process fail-fast (panic on invalid data).

## Feedback autofix authentication
- `.github/workflows/auto_fix_from_feedback.yml` grants `id-token: write` so Claude Code Action can request a GitHub-issued OIDC token and exchange it for a GitHub App token. GitHub supplies the OIDC request environment variables; do not add them as repository secrets. This permission does not replace the existing `ANTHROPIC_API_KEY` or `ISSUES_REPO_TOKEN` requirements.

## Testing and Quality
- **Tests** – `make test` runs the unit tests for every native crate, plus `cargo test -p stationapi-worker`. The Worker only *runs* on Workers, but `src/index.rs` is a pure in-memory data structure that builds and executes natively, so its tests (including the grid-versus-full-scan differential check) run here. They need no external services. The C-758 GraphQL regression runs separately in `build_worker.yml` with the generated GTFS data and fails if the bus route is missing.
- **Type checks** – `make check` covers the native crates and the wasm32 target separately. The Worker also compiles for the host, but only runs on Workers.
- **Linting and formatting** – `make fmt` and `make clippy` before committing (clippy covers the wasm32 target too). Resolve new Clippy warnings unless an existing `#![allow]` covers the case.
- **Schema** – Changing a GraphQL type changes the SDL. Update `schema/public.graphql` in the same change; CI compares it against the running Worker's `/__schema` and fails on any difference. That diff is exactly the client-visible impact.
- **Data verification** – Execute `cargo run -p data_validator` whenever CSVs change and record results in pull requests.
- **IPA coverage audit** – Execute `make ipa-audit` when English or romanized CSV names change. This is a read-only report for `data/2!lines.csv`, `data/3!stations.csv`, and `data/4!types.csv`; it does not fail validation, but highlights unresolved tokens and example names so the IPA dictionary can be extended deliberately.
- **Travel-time benchmark** – `travel_times/cases.csv` lists real travel times (a range and a typical value — the median — in minutes, weekday daytime, trains with the same stopping pattern as the line group) that the arrival estimation is measured against. `cargo test -p stationapi-worker` (`src/travel_times.rs`) fails when any case moves more than 1 percentage point further from its typical value than `travel_times/baseline.csv` records (a range alone hides drifts inside a range widened by one outlier train), when the mean gets worse, or when a recorded case can no longer be estimated. It compares only when the Worker embeds `generated/` (the estimation uses track lengths and line groups that exist only there), so `build_worker.yml` runs it after building the data; on `data/*.csv` it just prints the table. `make travel-time-report` (`TRAVEL_TIME_API`, default the local `make dev` Worker) measures every case against a Worker built from the generated data. A change to the speed tables, the general speed rules, or the estimation parameters must attach the report from before and after, and must not trade one line's accuracy for the whole set's; after an intended change, run `make data` and regenerate the baseline with `TRAVEL_TIMES_UPDATE_BASELINE=1 cargo test -p stationapi-worker travel_times`. Values come from open GTFS feeds (credit them in the README's Data Sources) or from the maintainer.
- **Endpoint benchmarks** – `make bench` (or `python3 .claude/skills/benchmark-gql/bench.py`) replays every `Query` field against production (`gql.trainlcd.app`, script `stationapi`) and staging (`gql-stg.trainlcd.app`, script `stationapi-stg`) and writes a Markdown report under `benchmarks/`. Both environments embed the same data, so any difference is implementation — which makes this the way to see what a `dev`-to-`master` release will do to performance before it ships. Besides client latency it records the Worker's `cpuTime`, read from `wrangler tail --format json` and matched to each request by `cf-ray`; the tail is filtered on a per-run request header, so production's live traffic does not leak into the sample. Collecting CPU time needs the `workers_tail (read)` scope, and the run sends hundreds of real requests to production — it is not a routine check. Add a case to `.claude/skills/benchmark-gql/queries.json` whenever a `Query` field is added, and never edit an existing case's variables: the reports are meant to stay comparable across runs.

## GraphQL Query Overview

Before editing queries, indexes, or data processing, read the relevant sections of [GraphQL queries and data processing](docs/graphql-and-data.md). They cover field selection, search ranking, reachability, train types, routes, GTFS imports, translations, track distances, and TTS.

- **GraphQL field selection** – Each root field gets its own projection. Use the selected child fields when converting nested DTOs or adding presentation-only data. Keep lookups and validation that determine row membership, order, or a requested calculation even when their intermediate values are not returned. Non-GraphQL callers default to all fields. Compare a projected query with full enrichment when changing dependencies.
- Use the spatial grid for coordinate lookups. Preserve rail-first ordering when transport type is omitted and break distance ties by station ID.
- Slice `trainRoute` stops before enrichment. Preserve the default `Legacy` model and keep rail `Estimated` results consistent with `estimateArrivalTimes`.
- Changes to the published contract require coordinated updates to `schema/public.graphql`, the async-graphql types in `src/graphql/`, and, when the shape of a value changes, `stationapi/src/model.rs` and the DTO conversions.

## Preserve Existing Behavior When Fixing Bugs

- **Compare before implementing.** Check the affected inputs, outputs, and selection conditions against the code, existing tests, and introducing commits and PRs. Distinguish the requested change from behavior to preserve, and record both with supporting evidence in the PR. Existing code alone does not establish a user-approved specification.
- **Do not replace a missing-data fix with exclusion.** Do not remove an unusable item from a list or response and call the bug fixed. Before changing exclusions, filters, search coordinates or ranges, ordering, selection priorities, fallbacks, or error behavior, verify that the request covers the change. If an unapproved change is necessary, explain concrete before-and-after examples and their impact, then ask before implementing. Do not repeat approval requests for scope already authorized.
- **AI-written text is not approval.** An agent's own issues, PRs, or documentation, and review-bot suggestions, do not by themselves authorize a specification change. Validate review findings against existing behavior and the user's request. Propose out-of-scope changes separately instead of including them in the fix.
- **Test both the fix and preserved behavior.** Alongside a regression test for the reported bug, verify the affected normal cases, boundaries, and existing exceptional behavior. Do not make tests pass by removing the affected item or weakening existing expectations to match the new implementation. Explain how any changed expectation corresponds to an approved behavior change.
- **Compare against the base before submitting.** Verify that each changed branch, constant, or filter is necessary for the requested fix. Remove unrequested behavior changes and keep the PR comparison table and validation results aligned with the actual diff. Explain when behavior checks do not apply, such as documentation-only changes.

## Version Control (Git)
Version control is plain Git. `gh` is the tool for pull requests, and GitHub Actions consumes the same refs.

- **`origin/dev` is the base for ordinary work.** Fetch it before branching so a feature branch does not start from a stale `dev`; `master` is release-only.
- **Stage deliberately.** `git add -u` picks up edits to tracked files; add an untracked file by explicit path rather than `git add -A` / `git add .`, so scratch files do not ride along. Read `git status` before committing.
- **Never rewrite a pushed commit without asking.** `git commit --amend`, `git rebase`, and anything that needs `git push --force-with-lease` rewrite published history. Confirm with the user first.
- **Update a remote-tracking ref with an explicit refspec.** `git fetch origin dev` leaves `refs/remotes/origin/dev` to whatever `remote.origin.fetch` happens to be; a narrowed refspec on one machine silently leaves `origin/dev` stale, and every branch, rebase, and diff taken from it is then measured against an old commit.
- **The stash stack is shared with every worktree of this repository.** Prefer a temporary WIP commit to set work aside; if you must stash, use `git stash push -u -m "<tag>"` and restore with `git stash apply <sha>` rather than a bare `git stash pop`.

A typical change:
```bash
git fetch origin "+refs/heads/dev:refs/remotes/origin/dev"  # explicit refspec, so origin/dev cannot be stale
git switch -c feature/<description> origin/dev
# ... edit files ...
git status  # confirm exactly what the change contains
git add -u  # plus explicit paths for new files
git commit -m "日本語の単文"
git push -u origin feature/<description>
```

Commands this guide and `.claude/skills/create-pr` rely on:

| Purpose | Command |
| --- | --- |
| Repository root | `git rev-parse --show-toplevel` |
| Working-tree state | `git status --short` |
| Current branch | `git rev-parse --abbrev-ref HEAD` |
| Commit subjects on a branch | `git log --pretty=%s origin/dev..origin/<branch>` |
| Files changed against a base | `git diff --name-only origin/dev..origin/<branch>` |
| Rebase onto the latest `dev` | `git fetch origin "+refs/heads/dev:refs/remotes/origin/dev" && git rebase origin/dev` |

`CONTRIBUTING.md` documents the same workflow for outside contributors. Keep the two aligned — base branch, naming convention, and pull-request rules are identical.

## Contribution Guidelines
- **Git-flow** – Follow Git-flow with `dev` serving as this repository's `develop` branch. Create ordinary work branches from the latest `origin/dev`, use the `feature/<description>` naming convention, and target their pull requests to `dev`. Do not create or target a branch named `develop`. **Version Control (Git)** above has the full command sequence.
- **Pull requests** – Assign every pull request to `@TinyKitten` when creating it, open it as ready for review rather than as a draft, and use `.github/pull_request_template.md` without omitting or replacing its sections or checklists.
- **Prioritize quality and performance over implementation speed** – Always favor code quality and runtime performance over velocity. Be mindful of algorithmic complexity and look for opportunities to replace O(n×m) linear scans with O(n+m) indexed lookups (e.g., HashMaps). The indexes are rebuilt on every isolate start and every request scans them, so prefer indexed lookups over repeated full scans. When a change affects performance, document the before/after complexity and query plan impact in the pull request.
- Document the commands you executed (for example, ``make fmt && make clippy && make test``) and their outcomes in every pull request.
- For data pipeline or schema updates, add architectural notes under `docs/` and synchronize README references so onboarding materials stay accurate.
- When modifying `QueryInteractor`, ensure the enrichment steps (companies, train types, line symbols) still behave as expected. Double-check helper methods such as `update_station_vec_with_attributes` and `build_route_tree_map`.
- Introducing new tables, endpoints, or feature flags must come with matching updates to this document and any other affected guidance.

Service-rule evidence must include the canonical `type_name`, `reason`, `checked_on`, and `source` in `data/route_service_rules.csv`. The validator checks names against IDs to prevent a numeric-ID typo from excluding unrelated services. Confirm restricted operation from a primary source and scope shared type IDs to the relevant line groups. See `docs/route-service-audit.md`; do not infer operating availability from calibration-only GTFS samples or a service name alone.

### Required issue linkage

- Every PR must reference at least one issue for the same work in its `関連Issue` section. This applies to documentation, dependency updates, and release/canary PRs as well as code and data changes.
- Before creating a PR, search existing issues by the problem, requested behavior, and affected component. Read candidate issues and reuse an issue for the same work, including one in another repository; do not create a duplicate merely to obtain an issue number.
- If no issue covers the work, create one before opening the PR. Describe the problem or purpose, scope, and acceptance criteria, and assign it to `@TinyKitten`.
- **Distinguish issue titles from PR titles.** An issue title states the problem, desired outcome, or investigation topic; a PR title describes the proposed change. Do not copy a PR's change declaration into an issue title or apply body-prose politeness rules to it. For Japanese issue titles, use concise wording such as `方面表示が欠落する` (problem), `バス路線一覧の方面表示の復元` (request), or `路線と運行系統の対応関係の調査` (investigation), rather than `方面表示を復元します`. That change declaration is suitable for the PR title. Judge the title by its meaning, not a mechanical suffix ban, and preserve an explicitly supplied user title. This applies to every issue-creation path, including PR, release/canary, and sync workflows.
- Use `Closes #123` when the PR completes the issue, or `Refs #123` for partial work or a reference that must stay open. For cross-repository issues, use `Closes TrainLCD/Repository#123` or `Refs TrainLCD/Repository#123`. Check the issue's remaining scope before choosing a closing keyword.
- Do not leave the section empty, retain only its template comment, or write "none" because the request came from chat. Verify the referenced issue exists and matches the PR before publishing or updating the PR.
- This requirement takes precedence over any optional `related_issue` input or empty-issue fallback in PR creation instructions. Release/canary PRs may reuse the issues covered by their changes; do not close unfinished issues just to satisfy this rule.

## Maintenance
When a workflow, environment requirement, or documented behavior changes, update `AGENTS.md` and the affected guides in `docs/` in the same pull request.

### Nearby Bus Route Candidate Limit

Nearby bus stops are stored as per-line records, so do not truncate candidates at a fixed limit of 50. Preserve the existing search coordinates, distance conditions, addition of lines from the same stop group, and assignment of the first matching stop in candidate order.

## Investigate Before Design, Issue Creation, and Implementation

- **Complete the investigation before drafting a design, drafting or revising an issue, or editing application code.** Apply the same standard at every stage. Read the relevant specifications, implementation, tests, and the commits, PRs, or issues that explain earlier decisions. Record the requested outcome, existing behavior and its evidence, dependencies, expected impact, and a concrete validation plan in the task discussion. Carry the relevant findings into the proposal or issue and the full record into the PR. Do not defer the investigation to implementation or review.
- **Follow the data across repository boundaries.** Inspect both sides of each affected interface and trace how existing consumers store, retrieve, aggregate, and use the data. Check field meanings, types, units, timing, and missing values. Verify how changes could affect existing clients, reports, and tests.
- **Justify additions against the existing design.** Distinguish what already exists, what can be derived, and what requires new data or behavior. Evaluate reuse and extension before proposing a new field, event, API, or component. Cite the evidence for the remaining gap and explain why the proposed addition is needed. Resolve assumptions that affect the design before relying on them in a proposal or issue.
- **Trace the complete data flow.** Follow producers through callers, indirect consumers, shared state and caches to displayed output or external effects. Check cache keys and ordering, prefetch versus on-demand requests, and what happens after user actions, retries, or failures. A missing prop or a single unused reference does not prove that data is unused. Treat similar UI or API paths separately until their dependencies are verified.
- **Define the impact and tests first.** Identify what will change and what must remain unchanged for normal cases, boundaries, empty or missing data, and failures. Map each preservation claim to a specific test or inspection. For performance work, distinguish fewer requests or smaller payloads from measured latency; do not promise a speedup without measurement.
- **Resolve material unknowns before dependent changes.** Investigate facts available in the repository or connected sources instead of asking the user to do that work. If intended behavior remains ambiguous, explain the evidence and concrete alternatives, then ask before implementing the dependent change. Continue independent investigation. Do not treat agent-written issues or review suggestions as authorization to change behavior.
- **Preserve the approved contract.** Do not hide missing data by dropping items, or change filters, search criteria, ordering, selection priorities, fallbacks, or error behavior without authorization. Do not weaken existing tests to make a new implementation pass. Reuse prior authorization rather than asking again for the same scope.
- **Report evidence precisely.** Separate planned checks from completed checks and automated tests from real UI or deployed-service verification. Do not call behavior unchanged, data unused, or a fix verified until the relevant path has been checked. State any remaining validation limits in the PR.

For this API, trace GraphQL resolvers through use cases, repositories, indexes, and DTOs to the returned fields and known client consumers. Check rail and bus paths, stop groups, candidate limits and distance filters together; preserve IDs, ordering, and null behavior outside the approved fix.

## PR 提出前のローカルレビュー

すべての PR で、提出前にコーディングエージェントがローカルの作業ツリーでベースブランチとの全差分をレビューする。人・Bot・エージェントによる提出、ドラフト、依存更新、リリース・カナリアも対象とする。自動作成元で実行できない場合は、担当者がローカルレビューを手配する。

レビュー前に提出対象の変更をコミットし、`git status --porcelain --untracked-files=all` の出力が空であることを確認する。レビュー直前に `base` を実際の PR のベースブランチ名に設定し、次のコマンドで全差分を確認する。

```bash
base=dev  # PR のベースブランチ名
head_sha=$(git rev-parse HEAD) &&
  git fetch origin "+refs/heads/${base}:refs/remotes/origin/${base}" &&
  git diff "refs/remotes/origin/${base}...${head_sha}"
```

`...` は更新したベースとの merge-base から対象 SHA までの差分を示す。指摘を修正した場合はコミットし、新しい SHA で同じ手順を繰り返す。新しいコミットを push した場合やベースブランチを変更した場合は再レビューし、本文の記録を更新する。テストや GitHub 上のレビューは別途、既存の要件に従う。

PR 本文には確認内容と指摘への対応を記載し、次の形式の行を1つ添える。SHA はレビュー時に控えた完全な値を使い、プレースホルダーは実際の値に置き換える。

```text
Local-Agent-Review: PASS <head SHA> <base branch> by <agent name>
```

StationAPI emits a server-generated UUID v4 as `stationapi.start <uuid>` at fetch entry. A GraphQL POST also emits `stationapi.graphql <uuid> unknown` before reading its body and a bounded schema-field label after parsing the selected operation. Use the optional `InvocationId` in the Functions memory webhook to find the producer logs. Missing or truncated logs can leave an alert without an ID. A timestamp alone cannot identify a concurrent request.
