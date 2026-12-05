//! StationAPI を Cloudflare Workers 上で動かす。
//!
//! かつてはオンプレのサーバーが gRPC-Web を返し、BFF が GraphQL へ変換していた。
//! こちらは GraphQL をそのまま返すので BFF を挟まない。
//!
//! 公開スキーマは schema/public.graphql が正で、CI が SDL を
//! 突き合わせる。エンドポイントはクライアント互換のためサブドメイン直下
//! (`/`) でクエリを受ける。`/__schema` などの内部向けは `__` を前置して区別する。
//!
//! 鉄道と停留所の検索索引を埋め込み、バスの系統・停車順は Static Assets から取得する。
//! UseCase 層は共有のまま、repository トレイトの実装だけを差し替えている。

mod bus_assets;
mod graphql;
mod index;
mod repository;
mod station_data;
#[cfg(test)]
mod travel_times;

use async_graphql::http::GraphiQLSource;
use async_graphql::Request as GqlRequest;
use worker::*;

use stationapi::use_case::interactor::query::QueryInteractor;

use repository::{
    MemCompanyRepository, MemLineRepository, MemStationRepository, MemTrainTypeRepository,
};

pub type Interactor = QueryInteractor<
    MemStationRepository,
    MemLineRepository,
    MemTrainTypeRepository,
    MemCompanyRepository,
>;

#[cfg(test)]
fn interactor() -> Interactor {
    interactor_with_assets(Default::default())
}

fn interactor_with_assets(assets: bus_assets::BusAssets) -> Interactor {
    QueryInteractor {
        fields: Default::default(),
        station_fields: Default::default(),
        station_repository: MemStationRepository(assets.clone()),
        line_repository: MemLineRepository(assets.clone()),
        train_type_repository: MemTrainTypeRepository(assets),
        company_repository: MemCompanyRepository,
    }
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    console_error_panic_hook::set_once();
    // Workers は 500 の本文を伏せるので、失敗理由をログに残す
    let result = route(req, env).await;
    if let Err(e) = &result {
        console_error!("request failed: {e}");
    }
    result
}

async fn route(req: Request, env: Env) -> Result<Response> {
    let method = req.method();
    let path = req.path();

    if method == Method::Options {
        return preflight();
    }
    // 疎通確認用。データに一切触らないので、/__health との差を見れば
    // データ初期化のコストを外から切り分けられる。
    if method == Method::Get && path == "/__ping" {
        return Response::ok("pong");
    }
    if method == Method::Get && path == "/__health" {
        return Response::ok(format!(
            "stations={} lines={} companies={}",
            index::stations().len(),
            index::lines().len(),
            index::companies().len()
        ));
    }
    // スキーマを配る。CI はこれと schema/public.graphql を突き合わせる。
    if method == Method::Get && path == "/__schema" {
        let schema = graphql::build_schema(interactor_with_assets(bus_assets::BusAssets::new(env)));
        return with_cors(Response::ok(schema.sdl())?);
    }
    // クライアント互換のため、サブドメイン直下で GraphQL を受ける
    if method == Method::Get && path == "/" {
        return Response::from_html(GraphiQLSource::build().endpoint("/").finish());
    }
    if method == Method::Post && path == "/" {
        return handle_graphql(req, env).await;
    }

    Response::error("Not Found", 404)
}

async fn handle_graphql(mut req: Request, env: Env) -> Result<Response> {
    let body = req.text().await?;
    let request: GqlRequest = serde_json::from_str(&body)
        .map_err(|e| Error::RustError(format!("GraphQL リクエストを解釈できません: {e}")))?;

    let schema = graphql::build_schema(interactor_with_assets(bus_assets::BusAssets::new(env)));
    let response = schema.execute(request).await;

    let payload = serde_json::to_string(&response)
        .map_err(|e| Error::RustError(format!("GraphQL レスポンスを作れません: {e}")))?;

    let headers = Headers::new();
    headers.set("content-type", "application/json")?;
    headers.set("access-control-allow-origin", "*")?;
    Ok(Response::ok(payload)?.with_headers(headers))
}

fn preflight() -> Result<Response> {
    let headers = Headers::new();
    headers.set("access-control-allow-origin", "*")?;
    headers.set("access-control-allow-methods", "POST,GET,OPTIONS")?;
    headers.set("access-control-allow-headers", "content-type")?;
    headers.set("access-control-max-age", "86400")?;
    Ok(Response::empty()?.with_headers(headers))
}

fn with_cors(response: Response) -> Result<Response> {
    let headers = Headers::new();
    headers.set("access-control-allow-origin", "*")?;
    headers.set("content-type", "text/plain; charset=utf-8")?;
    Ok(response.with_headers(headers))
}

#[cfg(test)]
mod route_metadata_tests {
    use std::future::Future;
    #[test]
    fn schema_and_response_expose_the_evaluated_service() {
        let schema = crate::graphql::build_schema(crate::interactor());
        if let Ok(path) = std::env::var("STATIONAPI_SCHEMA_OUT") {
            std::fs::write(path, schema.sdl()).unwrap();
        }
        let future = schema.execute("{ connectedRoutes(fromStationGroupId: 1130221, toStationGroupId: 9930138) { totalSeconds legs { recommendedGroupId trainTypes { groupId } } } }");
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let result = match std::pin::pin!(future).poll(&mut context) {
            std::task::Poll::Ready(value) => value,
            _ => panic!("in-memory execution must complete"),
        };
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let data = result.data.into_json().unwrap();
        for route in data["connectedRoutes"].as_array().unwrap() {
            assert!(route["totalSeconds"].as_i64().unwrap() > 0);
            for leg in route["legs"].as_array().unwrap() {
                assert!(leg["trainTypes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tt| tt["groupId"] == leg["recommendedGroupId"]));
            }
        }
    }
}

#[cfg(test)]
mod iwamotocho_graphql_tests {
    use std::future::Future;

    #[test]
    fn shinjuku_express_stops_at_iwamotocho_in_both_directions() {
        let schema = crate::graphql::build_schema(crate::interactor());
        let future = schema.execute(
            r"{
                outbound: lineGroupStations(lineGroupId: 251) { id stopCondition }
                inbound: lineGroupStations(lineGroupId: 285) { id stopCondition }
                local: lineGroupStations(lineGroupId: 87) { id stopCondition }
            }",
        );
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let result = match std::pin::pin!(future).poll(&mut context) {
            std::task::Poll::Ready(value) => value,
            _ => panic!("in-memory execution must complete"),
        };
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let data = result.data.into_json().unwrap();
        for (group, expected) in [("outbound", "Not"), ("inbound", "Not"), ("local", "All")] {
            let rows = data[group].as_array().unwrap();
            for (id, condition) in [(9930407, expected), (9930408, "All"), (9930409, "All")] {
                let station = rows.iter().find(|row| row["id"] == id).unwrap();
                assert_eq!(station["stopCondition"], condition, "{group}: {id}");
            }
        }
    }
}
