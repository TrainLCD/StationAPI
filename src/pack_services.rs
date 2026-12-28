//! Partition bus services at build time. A line and all its stop sequences are
//! kept together, so looking up either end of a trip needs the same asset.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::{fs, io::Write, path::Path};

use super::NULL_I32;

// station_cd, type_cd, line_group_cd, pass, original public SST id
type Row = [i32; 5];
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn write_catalog(out: &Path, entries: BTreeMap<i32, i32>) -> Result<()> {
    let mut file = std::io::BufWriter::new(fs::File::create(out)?);
    for (key, page) in entries {
        file.write_all(&key.to_le_bytes())?;
        file.write_all(&page.to_le_bytes())?;
    }
    file.flush()?;
    Ok(())
}

// Rows are ordered by station and public id. The single secondary index
// orders those same rows by group and public id (the stop sequence).
fn pack_rows(rows: &mut [Row]) -> (Vec<u8>, Vec<u8>) {
    rows.sort_unstable_by_key(|r| (r[0], r[4]));
    let mut by_group: Vec<_> = (0..u32::try_from(rows.len()).expect("too many service rows"))
        .filter(|&i| rows[i as usize][2] != NULL_I32)
        .collect();
    by_group.sort_unstable_by_key(|&i| {
        let r = &rows[i as usize];
        (r[2], r[4])
    });
    (
        rows.iter()
            .flatten()
            .flat_map(|v| v.to_le_bytes())
            .collect(),
        by_group.into_iter().flat_map(u32::to_le_bytes).collect(),
    )
}

pub fn write(out: &Path, rows: Vec<Row>, bus_stations: &HashMap<i32, i32>) -> Result<()> {
    // The transfer-line list only needs to exclude stops whose grouped
    // services all pass through. Do not load service pages to answer it.
    let mut stops = BTreeMap::new();
    for &[station, _, group, pass, _] in &rows {
        if group != NULL_I32 {
            *stops.entry(station).or_insert(false) |= pass != 1;
        }
    }
    let pass_only: Vec<u8> = stops
        .into_iter()
        .filter(|(_, stops)| !stops)
        .flat_map(|(station, _)| station.to_le_bytes())
        .collect();
    fs::write(out.join("pass-only-stations.bin"), pass_only)?;

    // A through-service group can include rail and several lines. Keep every
    // participating line embedded so station- and group-keyed reads agree.
    let mut lines = csv::Reader::from_path(out.join("lines.csv"))?;
    let headers = lines.headers()?.clone();
    let col = |name| headers.iter().position(|h| h.trim() == name);
    let mut line_order = Vec::new();
    let mut eligible = HashSet::new();
    let transport = col("transport_type");
    let line_cd = col("line_cd").ok_or("missing line_cd")?;
    for row in lines.records() {
        let row = row?;
        if transport.and_then(|i| row.get(i)).map(str::trim) == Some("1") {
            let id = row[line_cd].trim().parse::<i32>()?;
            if eligible.insert(id) {
                line_order.push(id);
            }
        }
    }
    let bus_line = |station: i32| bus_stations.get(&station).copied();
    let mut group_lines = HashMap::new();
    let mut mixed = HashSet::new();
    for &[station, _, group, _, _] in &rows {
        if group == NULL_I32 {
            continue;
        }
        let line = bus_line(station).filter(|id| eligible.contains(id));
        let first = *group_lines.entry(group).or_insert(line);
        if first != line {
            mixed.extend(first);
            mixed.extend(line);
        }
    }
    eligible.retain(|line| !mixed.contains(line));

    let mut embedded = Vec::new();
    let mut by_line = BTreeMap::<i32, Vec<Row>>::new();
    for row in rows {
        if let Some(line) = bus_line(row[0]).filter(|id| eligible.contains(id)) {
            by_line.entry(line).or_default().push(row);
        } else {
            embedded.push(row);
        }
    }
    let (data, groups) = pack_rows(&mut embedded);
    fs::write(out.join("sst.bin"), data)?;
    fs::write(out.join("sst.group.idx"), groups)?;

    let mut types = csv::Reader::from_path(out.join("types.csv"))?;
    let headers = types.headers()?.clone();
    let cd = headers.iter().position(|h| h.trim() == "type_cd").unwrap();
    let id = headers.iter().position(|h| h.trim() == "id").unwrap();
    let mut type_rows = BTreeMap::new();
    let mut serial = 0;
    for row in types.records() {
        let row = row?;
        let Ok(code) = row[cd].trim().parse::<i32>() else {
            continue;
        };
        serial += 1;
        if let Ok(actual) = row[id].trim().parse::<i32>() {
            assert_eq!(actual, serial, "types.id must follow input order");
        }
        let serial_text = serial.to_string();
        let row: csv::StringRecord = row
            .iter()
            .enumerate()
            .map(|(i, v)| if i == id { &serial_text } else { v })
            .collect();
        type_rows.insert(code, row);
    }

    let write_types = |codes: &BTreeSet<i32>| -> Result<Vec<u8>> {
        let mut csv = csv::Writer::from_writer(Vec::new());
        csv.write_record(&headers)?;
        for code in codes {
            if let Some(row) = type_rows.get(code) {
                csv.write_record(row)?;
            }
        }
        Ok(csv.into_inner()?)
    };
    let embedded_types = embedded.iter().map(|r| r[1]).collect();
    fs::write(
        out.join("embedded-types.csv"),
        write_types(&embedded_types)?,
    )?;

    let assets = out.join("bus-assets");
    fs::create_dir_all(&assets)?;
    let mut line_pages = BTreeMap::new();
    let mut group_pages = BTreeMap::new();
    let mut page = Vec::<Row>::new();
    let mut page_id = 0;
    let flush = |page_id, rows: &mut Vec<Row>| -> Result<()> {
        let types = write_types(&rows.iter().map(|r| r[1]).collect())?;
        let (data, groups) = pack_rows(rows);
        let mut bytes = Vec::with_capacity(8 + types.len() + data.len() + groups.len());
        bytes.extend(u32::try_from(types.len())?.to_le_bytes());
        bytes.extend(u32::try_from(data.len())?.to_le_bytes());
        bytes.extend(types);
        bytes.extend(data);
        bytes.extend(groups);
        rows.clear();
        assert!(
            bytes.len() <= 25 * 1024 * 1024,
            "bus service asset exceeds 25 MiB"
        );
        fs::write(assets.join(format!("{page_id}.bin")), bytes)?;
        Ok(())
    };
    // Source order keeps neighboring routes from a GTFS feed on nearby pages.
    for line in line_order {
        let Some(rows) = by_line.remove(&line) else {
            continue;
        };
        // Small pages bound the cost of fetching one stop. Avoid splitting a
        // single line even if it has more stops than the target page size.
        if !page.is_empty() && page.len() + rows.len() > 2048 {
            flush(page_id, &mut page)?;
            page_id += 1;
        }
        line_pages.insert(line, page_id);
        for row in &rows {
            if row[2] != NULL_I32 {
                group_pages.insert(row[2], page_id);
            }
        }
        page.extend(rows);
    }
    if !page.is_empty() {
        flush(page_id, &mut page)?;
        page_id += 1;
    }
    fs::write(out.join("bus-page-count"), page_id.to_string())?;
    write_catalog(&out.join("bus.lines.idx"), line_pages)?;
    write_catalog(&out.join("bus.groups.idx"), group_pages)?;
    Ok(())
}
