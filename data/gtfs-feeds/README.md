# 追加バスGTFS

フィードごとに `zz_gtfs_<連番>_<地域名>.json` を追加します。
ファイル名は路線・停留所の永続IDに使うため、追加後は変更しないでください。
連番は、既存の設定の後に並ぶ値を選びます。

`excluded_route_ids` には、運休などで取り込まない `routes.txt` の `route_id` を指定できます。
該当する路線・便・停車時刻を除外します。運行再開時に見直せるよう、フィードの出典ページに理由と確認日を記録してください。

`name` はフィード名、`url` は現行ZIPのHTTPS URL、`source` は配布元、
`license` は利用条件です。 `company_cd` は事業者コードです。
既存事業者のときは `company` を省略します。新規事業者には
`company` で `name`、`kana`、`english`、`url` を指定します。
正式名称が `name` と異なる場合は `name_full` に指定します。
省略すると `name` が正式名称にも使われます。
同じ事業者の複数のフィードは同じ定義を使えます。

Worker のビルド時に、このディレクトリの JSON から GraphQL の `busDataLicenses` で返す一覧を生成します。
`source` には利用者が開ける公開ページを指定してください。認証情報や期限付きの取得 URL は含めません。
新しい利用条件に規約の固定 URL がある場合は、`src/pack_bus_licenses.rs` の `terms` に追加します。
利用条件の URL を特定できない場合は登録表記を保ち、`licenseUrl` に `null` を返します。

`allow_routes_without_trips` を `true` にすると、便が設定されていない路線を除外します。
季節路線を路線一覧に残すフィード向けの設定です。便はあるが停車順がない路線は引き続きエラーになります。

`https://api.odpt.org/` のフィードには既存の `ODPT_ACCESS_TOKEN` を使います。
展開済みのキャッシュは `data/gtfs-cache/<設定ファイル名から拡張子を除いたもの>/` に置きます。

`normalization: "daito_2026"` は、大東市の令和8年度配布原本に限った補正です。
`trips.txt` の Shift_JIS を UTF-8 に変換し、欠けている末尾任意列を空欄で補います。
`stops.txt` の総合文化センター3行にある小数点のカンマだけを修正します。
想定外のヘッダー・列数、UTF-8でもShift_JISでも復号できないバイト列はエラーとし、他フィードのCSV検証を緩めません。
原本修正時にはこの設定を見直してください。

`normalization: "isesaki_aozora_2026"` は、[伊勢崎市「あおぞら」](https://www.city.isesaki.lg.jp/kurashi_tetsuzuki/doro_kotsu/kokyokotsu/communitybus_aozora/19526.html)
の `feed_version=20260617_001` に限り、[南巡回の時刻表](https://www.city.isesaki.lg.jp/kurashi_tetsuzuki/doro_kotsu/kokyokotsu/communitybus_aozora/zikoku/21886.html)
と一致する8便（`TRP_000013_平日001`、`TRP_000013_毎日002`〜`008`）の
`route_id` を[北巡回](https://www.city.isesaki.lg.jp/kurashi_tetsuzuki/doro_kotsu/kokyokotsu/communitybus_aozora/zikoku/21880.html)
の `ROT_000012` から南巡回の `ROT_000013` に補正します。停車順は原本のままです。
改版時は南北の便の割り当てを再確認し、配布元で修正されたら設定を外してください。
[市の案内](https://www.city.isesaki.lg.jp/soshiki/tokeibu/kotsu/faq/basu/1477.html)では
1月1日は運休ですが、この版のカレンダーには運行が残っています。
StationAPI は日付別の運行可否を判定しないため、路線や停留所は除外しません。

配布元が HTTP のみに対応し、再配布条件を確認したフィードは、登録に
`"bundled_archive": true` を指定し、配布元の ZIP 原本を
`data/gtfs-archives/<登録ファイルの拡張子を除いた名前>.zip` に同梱できます。
この場合、`url` と `source` は原本の出典を示し、ビルドは同梱版を読み込みます。
更新時は配布条件と収録期間を確認して原本を差し替えてください。

PTD-HS は `url` を `https://www.ptd-hs.jp/GetContentData` とし、`ptd_hs` に
`agency_id` と `version` を文字列で指定します。`PTD_HS_ACCESS_KEY` は取得時にだけ使用します。
改正時は有効期間を確認して版を更新してください。会津バスの初回登録版は 2026-11-01〜2027-04-30 です。
展開先はフィードのキャッシュ配下の `<agency_id>-<version>/` です。
デプロイ時は同じ版の展開結果を暗号化してキャッシュします。アクセスキー変更時は旧版の `ptd-gtfs-v1-` キャッシュを削除してください。
会津バスに続くPTD-HSの登録ファイル名は `_ptd.json` で終えると版別キャッシュの対象になります。
