//! GTFS フィードの定義とダウンロード。

use std::fs;
use std::io::{Cursor, Read, Seek};
use std::path::Path;

use anyhow::{bail, Result};
use zip::ZipArchive;

use crate::{info, warn};

#[derive(Clone, Copy)]
pub struct GtfsFeed<'a> {
    /// ID の前置に使う。フィードをまたいだ ID の衝突を防ぐ。
    pub id: &'a str,
    pub name: &'a str,
    pub path: &'a str,
    pub url: &'a str,
    pub requires_consumer_key: bool,
}

pub const NAGOYA_CITY_BUS: GtfsFeed<'static> = GtfsFeed {
    id: "nagoya_city_bus",
    name: "名古屋市バス",
    path: "data/NagoyaCityBus-GTFS",
    url: "https://data.bodik.jp/dataset/c5794008-8053-42ab-99b9-ee7f6fdf9a9e/resource/125a1d12-7df6-489c-abde-911856e05d1b/download/20260328_bus-gtfs-jp.zip",
    requires_consumer_key: false,
};

pub const HOKKAIDO_CHUO_BUS: GtfsFeed<'static> = GtfsFeed {
    id: "hokkaido_chuo",
    name: "北海道中央バス",
    path: "data/HokkaidoChuoBus-GTFS",
    url: "https://ckan.hoda.jp/dataset/24d1dd70-5395-4d6b-b41f-0d83e8eabdb9/resource/dbadfccc-670e-49b9-be77-c3f346ee3160/download/hokkaido_chuo.zip",
    requires_consumer_key: false,
};

pub const HOKKAIDO_EXPRESS_BUS: GtfsFeed<'static> = GtfsFeed {
    id: "hokkaido_express",
    name: "北海道高速バス",
    path: "data/HokkaidoExpressBus-GTFS",
    url: "https://ckan.hoda.jp/dataset/24d1dd70-5395-4d6b-b41f-0d83e8eabdb9/resource/ccfd2358-c804-4cfe-b4fe-278c3f035c64/download/hokkaido-express_bus.zip",
    requires_consumer_key: false,
};

pub const JOTETSU_BUS: GtfsFeed<'static> = GtfsFeed {
    id: "jotetsu",
    name: "じょうてつバス",
    path: "data/JotetsuBus-GTFS",
    url: "https://ckan.hoda.jp/dataset/24d1dd70-5395-4d6b-b41f-0d83e8eabdb9/resource/fef98fef-6fe2-472f-bde3-9d4f0a509a4a/download/joutetsu.zip",
    requires_consumer_key: false,
};

pub const CHIYODA_KAZAGURUMA: GtfsFeed<'static> = GtfsFeed {
    id: "ward_chiyoda",
    name: "千代田区地域福祉交通「風ぐるま」",
    path: "data/ChiyodaKazaguruma-GTFS",
    url: "https://api-public.odpt.org/api/v4/files/odpt/HitachiAutomobileTransportation/Chiyoda_ALLLINES.zip?date=current",
    requires_consumer_key: false,
};

pub const BUNKYO_BGURU: GtfsFeed<'static> = GtfsFeed {
    id: "ward_tokyo_bunkyo",
    name: "文京区「Bーぐる」",
    path: "data/BunkyoBguru-GTFS",
    url: "https://api-public.odpt.org/api/v4/files/odpt/HitachiAutomobileTransportation/AllLines.zip?date=current",
    requires_consumer_key: false,
};

pub const ODAKYU_BUS: GtfsFeed<'static> = GtfsFeed {
    id: "west_odakyu",
    name: "小田急バス",
    path: "data/OdakyuBus-GTFS",
    url: "https://api.odpt.org/api/v4/files/odpt/OdakyuBus/AIILines.zip?date=current",
    requires_consumer_key: true,
};

pub const NISHI_TOKYO_BUS: GtfsFeed<'static> = GtfsFeed {
    id: "west_tokyo_nishi",
    name: "西東京バス",
    path: "data/NishiTokyoBus-GTFS",
    url: "https://api.odpt.org/api/v4/files/odpt/NishiTokyoBus/NTBus.zip?date=current",
    requires_consumer_key: true,
};

pub const MINATO_CHIIBUS: GtfsFeed<'static> = GtfsFeed {
    id: "ward_minato",
    name: "港区「ちぃばす」",
    path: "data/MinatoChiibus-GTFS",
    url: "https://gtfs-jp.buskita.com/fxc/gtfs.zip",
    requires_consumer_key: false,
};

pub(super) fn hokkaido_express_company_cd(agency_id: &str) -> Option<i32> {
    match agency_id {
        "4430001050451" => Some(258), // 北海道中央バス
        "7430001025970" => Some(259), // JR北海道バス
        "8450001008147" => Some(260), // 宗谷バス
        "8450001002208" => Some(261), // 道北バス
        "8460001000078" => Some(262), // 阿寒バス
        "2450001009068" => Some(263), // 沿岸バス
        "9430001021456" => Some(264), // 北海道バス
        "9430001033740" => Some(265), // 北都交通
        "5460301003048" => Some(266), // 網走バス
        _ => None,
    }
}

/// 便ごとの停車順を使って運行パターンを区別するフィードを判定する。
pub(super) fn uses_stop_order_patterns(feed_id: &str) -> bool {
    super::registered::is_registered(feed_id)
        || [
            HOKKAIDO_CHUO_BUS.id,
            HOKKAIDO_EXPRESS_BUS.id,
            JOTETSU_BUS.id,
            CHIYODA_KAZAGURUMA.id,
            BUNKYO_BGURU.id,
            ODAKYU_BUS.id,
            NISHI_TOKYO_BUS.id,
            MINATO_CHIIBUS.id,
        ]
        .contains(&feed_id)
}

pub const GTFS_FEEDS: &[GtfsFeed<'static>] = &[
    GtfsFeed {
        id: "toei",
        name: "都営バス",
        path: "data/ToeiBus-GTFS",
        url: "https://api-public.odpt.org/api/v4/files/Toei/data/ToeiBus-GTFS.zip",
        requires_consumer_key: false,
    },
    GtfsFeed {
        id: "seibu",
        name: "西武バス",
        path: "data/SeibuBus-GTFS",
        url: "https://api.odpt.org/api/v4/files/SeibuBus/data/SeibuBus-GTFS.zip",
        requires_consumer_key: true,
    },
    GtfsFeed {
        id: "tokyu_ota",
        name: "東急バス (大田区コミュニティバス)",
        path: "data/TokyuBus-OtaCity-GTFS",
        url: "https://api.odpt.org/api/v4/files/odpt/TokyuBus/tokyubus_community_OtaCity.zip?date=current",
        requires_consumer_key: true,
    },
    GtfsFeed {
        id: "tokyu_shinagawa",
        name: "東急バス (品川区コミュニティバス)",
        path: "data/TokyuBus-ShinagawaCity-GTFS",
        url: "https://api.odpt.org/api/v4/files/odpt/TokyuBus/tokyubus_community_ShinagawaCity.zip?date=current",
        requires_consumer_key: true,
    },
    GtfsFeed {
        id: "tokyu_meguro",
        name: "東急バス (目黒区コミュニティバス)",
        path: "data/TokyuBus-MeguroCity-GTFS",
        url: "https://api.odpt.org/api/v4/files/odpt/TokyuBus/tokyubus_community_MeguroCity.zip?date=current",
        requires_consumer_key: true,
    },
    GtfsFeed {
        // ODPT の files エンドポイントは date の指定が要る。`current` は当日有効な
        // ダイヤを指す (省略すると 404 になる)。
        id: "keio",
        name: "京王バス",
        path: "data/KeioBus-GTFS",
        url: "https://api.odpt.org/api/v4/files/odpt/KeioBus/AllLines.zip?date=current",
        requires_consumer_key: true,
    },
    GtfsFeed {
        id: "nagoya_srt",
        name: "名古屋市SRT",
        path: "data/NagoyaSRT-GTFS",
        url: "https://api-public.odpt.org/api/v4/files/odpt/NagoyaHousingCityPlanningBureau/NagoyaSRT_AllLines.zip?date=current",
        requires_consumer_key: false,
    },
];

/// ID をフィードで名前空間化する。
pub fn scoped_id(feed: &GtfsFeed, id: &str) -> String {
    format!("{}:{}", feed.id, id)
}

/// ODPT の `acl:consumerKey` を URL へ足す。`?date=current` が付いた URL もあるので
/// 区切り文字を選ぶ。
fn append_consumer_key(url: &str, token: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}acl:consumerKey={token}")
}

fn download_url(feed: &GtfsFeed) -> Result<String> {
    if !feed.requires_consumer_key {
        return Ok(feed.url.to_string());
    }
    let Ok(token) = std::env::var("ODPT_ACCESS_TOKEN") else {
        bail!("{} には ODPT_ACCESS_TOKEN が要る", feed.name);
    };
    Ok(append_consumer_key(feed.url, &token))
}

/// フィードを取得して展開する。既に展開済みなら何もしない。
///
/// 途中で失敗したら展開先を消す。中途半端なディレクトリを次回の実行が
/// 正常なフィードと見なしてしまうため。
pub fn download(feed: &GtfsFeed) -> Result<()> {
    download_with(feed, None)
}

pub(super) const PTD_HS_URL: &str = "https://www.ptd-hs.jp/GetContentData";

pub(super) fn download_ptd_hs(feed: &GtfsFeed, agency: &str, version: &str) -> Result<()> {
    download_with(feed, Some((agency, version)))
}

fn download_with(feed: &GtfsFeed, edition: Option<(&str, &str)>) -> Result<()> {
    if std::env::var("REJECTED_SAITAMA_GTFS")
        .is_ok_and(|ids| ids.split(',').any(|id| id == feed.id))
    {
        bail!("{} の ZIP はこのビルドで検証エラーになった", feed.name);
    }
    let path = Path::new(feed.path);
    if path.exists() {
        info!("{} は取得済みなのでダウンロードを省略する", feed.name);
        return Ok(());
    }

    match download_and_extract(feed, path, edition) {
        Ok(()) => Ok(()),
        Err(e) => {
            if path.exists() {
                if let Err(cleanup) = fs::remove_dir_all(path) {
                    warn!("{} の中途半端な展開先を消せなかった: {cleanup}", feed.name);
                }
            }
            Err(e)
        }
    }
}

fn download_and_extract(feed: &GtfsFeed, path: &Path, edition: Option<(&str, &str)>) -> Result<()> {
    info!("{} の GTFS を取得する", feed.name);

    if feed.url.starts_with("https://yamaguchi-opendata.jp/") && edition.is_none() {
        // 山口県の配布元は rustls がサポートしない TLS 1.2 の暗号スイートを使用する。
        let output = std::process::Command::new("curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--proto",
                "=https",
                "--retry",
                "2",
                feed.url,
            ])
            .output()?;
        if !output.status.success() {
            bail!("{} の取得に失敗: curl {}", feed.name, output.status);
        }
        extract_archive(Cursor::new(output.stdout), path)?;
        info!("{} を展開した", feed.name);
        return Ok(());
    }

    // `without_url()` で URL を落とす。付けたままだと acl:consumerKey が
    // エラーメッセージ経由でログへ出る。
    let url = download_url(feed)?;
    // 埼玉県の配布サーバーは User-Agent のないリクエストを HTTP 403 で拒否する。
    let mut builder = reqwest::blocking::Client::builder();
    let body = if let Some((agency, version)) = edition {
        builder = builder.redirect(reqwest::redirect::Policy::none());
        let key = std::env::var("PTD_HS_ACCESS_KEY").unwrap_or_default();
        if key.is_empty() {
            bail!("{} には PTD_HS_ACCESS_KEY が要る", feed.name);
        }
        Some(serde_json::to_vec(&serde_json::json!({
            "uid": key, "agency_id": agency, "type": "static", "version": version,
        }))?)
    } else {
        None
    };
    let client = builder.build()?;
    let mut retries = 0;
    let bytes = loop {
        let mut request = match &body {
            Some(body) => client
                .post(PTD_HS_URL)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone()),
            None => client.get(&url),
        };
        if feed.url.starts_with("https://opendata.pref.saitama.lg.jp/") {
            request = request.header(
                reqwest::header::USER_AGENT,
                "TrainLCD/StationAPI (GTFS data importer)",
            );
        }
        let result = match request.send() {
            Ok(response) => {
                let status = response.status();
                if !status.is_success() && !status.is_client_error() && !status.is_server_error() {
                    bail!("{} の取得に失敗: HTTP {status}", feed.name);
                }
                response
                    .error_for_status()
                    .and_then(|response| response.bytes())
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(bytes) => break bytes,
            Err(error) => {
                let error = error.without_url();
                let retryable = match error.status() {
                    Some(status) => {
                        status.is_server_error() || matches!(status.as_u16(), 408 | 429)
                    }
                    None => {
                        error.is_request()
                            || error.is_timeout()
                            || error.is_body()
                            || error.is_decode()
                    }
                };
                // 呼び出し元は通常の Display で記録するため、ここで下位原因まで含める。
                let error = anyhow::Error::new(error);
                if !retryable || retries == 2 {
                    bail!("{error:#}");
                }
                retries += 1;
                warn!("{} の取得を再試行する ({retries}/2): {error:#}", feed.name);
                std::thread::sleep(std::time::Duration::from_secs(retries));
            }
        }
    };

    extract_archive(Cursor::new(bytes), path)?;
    info!("{} を展開した", feed.name);
    Ok(())
}

pub(super) fn extract_archive(reader: impl Read + Seek, path: &Path) -> Result<()> {
    let mut archive = ZipArchive::new(reader)?;
    fs::create_dir_all(path)?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let Some(name) = file.enclosed_name().map(|n| n.to_owned()) else {
            continue;
        };
        if file.is_dir() || name.to_string_lossy().starts_with('.') {
            continue;
        }
        // ZIP 内のディレクトリ階層は捨ててファイル名だけを使う。
        let output_name = name
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| name.to_string_lossy().to_string());
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        fs::write(path.join(&output_name), &contents)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_a_temporary_failure_before_extracting() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for attempt in 1..=2 {
                let (mut stream, _) = listener.accept().unwrap();
                let reader = BufReader::new(&stream);
                for line in reader.lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                if attempt == 1 {
                    // レスポンスを送信せず切断し、取得時の通信エラーを再現する。
                    continue;
                }
                // 空の ZIP の end-of-central-directory レコード。
                let zip = b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    zip.len()
                )
                .unwrap();
                stream.write_all(zip).unwrap();
            }
        });
        let url = format!("http://127.0.0.1:{port}/feed.zip");
        let path =
            std::env::temp_dir().join(format!("stationapi-gtfs-{}-{port}", std::process::id()));
        let feed = GtfsFeed {
            url: &url,
            ..NAGOYA_CITY_BUS
        };
        download_and_extract(&feed, &path, None).unwrap();
        server.join().unwrap();
        fs::remove_dir(path).unwrap();
    }

    #[test]
    fn nagoya_srt_requests_the_current_edition_without_a_key() {
        let feed = GTFS_FEEDS
            .iter()
            .find(|feed| feed.id == "nagoya_srt")
            .unwrap();
        assert!(!feed.requires_consumer_key);
        let url = reqwest::Url::parse(&download_url(feed).unwrap()).unwrap();
        assert!(url
            .query_pairs()
            .any(|(key, value)| key == "date" && value == "current"));
    }

    #[test]
    fn consumer_key_uses_the_right_separator() {
        assert_eq!(
            append_consumer_key("https://example.com/a.zip", "T"),
            "https://example.com/a.zip?acl:consumerKey=T"
        );
        assert_eq!(
            append_consumer_key("https://example.com/a.zip?date=current", "T"),
            "https://example.com/a.zip?date=current&acl:consumerKey=T"
        );
    }
}
