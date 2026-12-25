# Worker deployment

See [Running and Deploying](../AGENTS.md#running-and-deploying) for local setup. Paths below are relative to the repository root.

## Branches and workflows

- **A branch determines the target, and the workflow file encodes it.** `dev` triggers `deploy_staging.yml` (staging, `stationapi-stg`); `master` triggers `deploy_production.yml` (production, `stationapi`). No other branch deploys anywhere. `build_worker.yml` and `ci.yml` run automatically only on pull requests matching their path filters. You can also run `build_worker.yml` manually to build and verify the Worker without deploying it.
- Each eligible deploy job cancels any in-progress deploy to the same environment before building. Staging and production have separate concurrency groups.
- **Never pick the environment with an expression.** Unlike `if:`, a job's `environment` applies whenever the job runs, so a computed name puts every branch and pull request into that environment's deployment history and hands them every secret it holds, `CLOUDFLARE_API_TOKEN` included. Each deploy workflow therefore hard-codes one `environment`, and `build_worker.yml` declares none. `workflow_dispatch` has no branch filter, so the deploy jobs also carry an `if:` pinning them to their branch.
- **The build steps live in `.github/actions/build-worker`,** a composite action all three workflows share, so verification and deployment build identically. A local action needs a checkout first, so each workflow runs `actions/checkout` with `persist-credentials: false` (the default leaves `GITHUB_TOKEN` in `.git/config`, readable by the third-party code `cargo install` and `npx` execute) and then calls the action.

## Data and build checks

- Registered GTFS downloads and extraction run in batches of up to four. Imports and company registration follow sorted filename order. CI caches the pinned worker-build executable by runner platform, image OS and tool version.
- The build retrieves registered Saitama Open Data feeds before preprocessing. On a publisher HTTP 403, it can use an unmodified official ZIP from `data/gtfs-archives/saitama/` only after checking the harvested publisher revision, source URL, license, archive digest and GTFS service dates. If the catalog returns HTTP 5xx, warn that the revision could not be confirmed and validate the registered source URL, digest, service dates and required files locally. Refresh its manifest and original ZIP together when the publisher changes the edition.
- Registered feeds with `bundled_archive: true` read their licensed publisher ZIP from `data/gtfs-archives/<registration-id>.zip`. Update the ZIP when the publisher changes the feed.
- **A deploy must not ship truncated data.** `preprocessor` only warns when a feed fails, so the deploy workflows pass `fail-on-missing-bus-feeds: true` and fail on any feed that did not import or any missing required GTFS file or directory. Without it, an empty or expired `ODPT_ACCESS_TOKEN` silently produces a dataset holding only the unauthenticated bus feeds and ships it. `build_worker.yml` has no environment and therefore no token, so it warns instead — the schema check still runs and the size check measures the data included in that build.
- **Generated-data tests.** After the build, `build_worker.yml` runs the C-758 and Isesaki Aozora GraphQL tests with `--ignored`. Missing routes fail these checks. The Aozora test counts both visits to the starting stop (28 stops on the north loop and 29 on the south loop) and verifies that each loop appears once in the reverse lookup.
- **Worker size.** CI packages the Worker with a Wrangler dry run and checks the uncompressed size of its upload modules against the 64 MiB limit. See [Workers limits](https://developers.cloudflare.com/workers/platform/limits/#worker-size).

## Secrets and token permissions

- **Required secrets.** `CLOUDFLARE_ACCOUNT_ID` is a repository secret. `CLOUDFLARE_API_TOKEN` and `ODPT_ACCESS_TOKEN` are environment secrets in both `staging` and `production`. wrangler cannot mint the API token — it has no such command, and the `wrangler login` OAuth token lacks the `API Tokens Write` scope that `POST /user/tokens` requires — so create it in the dashboard.
- **Scope the API token to what a deploy actually needs.** The `Edit Cloudflare Workers` template is convenient but also grants `Workers KV Storage: Edit`, `Workers R2 Storage: Edit`, and `Workers Tail: Read`, none of which this Worker uses. Build a custom token holding only:
  - Account — `Workers Scripts: Edit`, `Account Settings: Read`
  - Zone (`trainlcd.app`) — `Workers Routes: Edit`, which registers the custom domains
  - User — `User Details: Read`, `User Memberships: Read`

  Do not trim below that. Wrangler resolves the account through the user endpoints, and dropping them surfaces as an opaque `code 10000` authentication error rather than a permission message. Setting `CLOUDFLARE_ACCOUNT_ID` reduces how often wrangler needs the membership lookup but does not remove it.

## Local deploys and domain changes

- **Local deploys** use `make deploy` (staging) and `make deploy-production` (production). Both refuse to run outside their branch. wrangler is invoked through `npx` pinned to `WRANGLER_VERSION`, which appears in the `Makefile`, in both deploy workflows, and as the composite action's default; keep the four in step. wrangler 4 warns when `--env` is omitted with multiple environments defined, so the staging target passes `--env=""` explicitly.
- `wrangler deploy` always runs the `build.command` in `wrangler.jsonc` (`python3 scripts/build_worker.py`); wrangler offers no flag to skip it. Anything that deploys therefore needs the Rust toolchain, the wasm32 target, and `worker-build` on `PATH`.
- The bus assets and Wasm module are deployed together, so **a data change needs a rebuild and a redeploy**. It is not picked up at runtime.
- A custom domain cannot be registered twice. When moving a domain, remove it from the old Worker and deploy that first.
