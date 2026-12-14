use std::path::Path;

// 福井鉄道の公式表記は FUKUBU LINE。
// https://fukutetsu.jp/cms/uploads/upload_184.pdf
#[test]
fn fukubu_line_uses_the_same_reading_for_display_and_search() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/2!lines.csv");
    let mut reader = csv::Reader::from_path(path).unwrap();
    let headers = reader.headers().unwrap().clone();
    let column = |name: &str| headers.iter().position(|h| h == name).unwrap();
    let id = column("line_cd");
    let mut lines = reader
        .records()
        .map(Result::unwrap)
        .filter(|row| &row[id] == "99421");
    let line = lines.next().expect("missing Fukubu Line");
    assert!(lines.next().is_none(), "duplicate line_cd 99421");

    assert_eq!(&line[column("line_name_k")], "フクイテツドウフクブセン");
    for field in ["line_name_r", "line_name_rn"] {
        assert_eq!(&line[column(field)], "Fukui Railway Fukubu Line", "{field}");
    }
    assert_eq!(&line[column("line_name_ko")], "후쿠이 철도 후쿠부선");
}
