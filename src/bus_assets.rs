//! Request-scoped access to versioned bus service assets. The embedded
//! directories route a line or service group to its page without any I/O.
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::index::{self, ServiceTable, SstRecord, TypeRecord};
use stationapi::domain::error::DomainError;

const LINE_PAGES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bus.lines.idx"));
const GROUP_PAGES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bus.groups.idx"));

fn page_for(directory: &[u8], key: i32) -> Option<i32> {
    let rows = directory.as_chunks::<8>().0;
    rows.binary_search_by_key(&key, |r| i32::from_le_bytes(r[..4].try_into().unwrap()))
        .ok()
        .map(|i| i32::from_le_bytes(rows[i][4..].try_into().unwrap()))
}

type PageCache = VecDeque<(i32, Arc<Page>)>;

#[derive(Clone, Default)]
pub(crate) struct BusAssets {
    #[cfg(target_arch = "wasm32")]
    env: Option<worker::Env>,
    cache: Arc<Mutex<PageCache>>,
}

impl BusAssets {
    pub fn new(_env: worker::Env) -> Self {
        Self {
            #[cfg(target_arch = "wasm32")]
            env: Some(_env),
            ..Self::default()
        }
    }

    pub async fn for_lines(&self, ids: impl Iterator<Item = i32>) -> Result<Services, DomainError> {
        self.load(ids.filter_map(|id| page_for(LINE_PAGES, id)).collect())
            .await
    }

    pub async fn for_groups(&self, ids: &[u32]) -> Result<Services, DomainError> {
        self.load(
            ids.iter()
                .filter_map(|&id| page_for(GROUP_PAGES, id as i32))
                .collect(),
        )
        .await
    }

    pub async fn for_stations(&self, ids: &[u32]) -> Result<Services, DomainError> {
        self.for_lines(
            ids.iter()
                .filter_map(|&id| index::station_by_cd(id as i32))
                .map(|s| s.line_cd),
        )
        .await
    }

    pub async fn for_station_groups(&self, ids: &[u32]) -> Result<Services, DomainError> {
        self.for_lines(
            ids.iter()
                .flat_map(|&id| index::stations_by_group(id as i32))
                .map(|s| s.line_cd),
        )
        .await
    }

    async fn load(&self, ids: BTreeSet<i32>) -> Result<Services, DomainError> {
        let mut services = Services::default();
        for id in ids {
            let cached = self
                .cache
                .lock()
                .unwrap()
                .iter()
                .find(|(key, _)| *key == id)
                .map(|(_, p)| p.clone());
            let page = match cached {
                Some(p) => p,
                None => {
                    let bytes = self.read(id).await.map_err(|e| {
                        DomainError::Unexpected(format!("read bus asset {id}: {e}"))
                    })?;
                    let p = Arc::new(Page::parse(bytes).map_err(|e| {
                        DomainError::Unexpected(format!("invalid bus asset {id}: {e}"))
                    })?);
                    let mut cache = self.cache.lock().unwrap();
                    cache.push_front((id, p.clone()));
                    cache.truncate(4);
                    p
                }
            };
            services.pages.insert(id, page);
        }
        Ok(services)
    }

    #[cfg(target_arch = "wasm32")]
    async fn read(&self, id: i32) -> Result<Vec<u8>, String> {
        use worker::send::IntoSendFuture;
        async {
            let assets = self
                .env
                .as_ref()
                .ok_or("missing Worker environment")?
                .assets("BUS_ASSETS")
                .map_err(|e| e.to_string())?;
            let mut response = assets
                .fetch(format!("https://assets.invalid/{id}.bin"), None)
                .await
                .map_err(|e| e.to_string())?;
            if response.status_code() != 200 {
                return Err(format!("HTTP {}", response.status_code()));
            }
            response.bytes().await.map_err(|e| e.to_string())
        }
        .into_send()
        .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn read(&self, id: i32) -> Result<Vec<u8>, String> {
        std::fs::read(format!("{}/bus-assets/{id}.bin", env!("OUT_DIR"))).map_err(|e| e.to_string())
    }
}

struct Page {
    bytes: Vec<u8>,
    rows_start: usize,
    groups_start: usize,
    types: HashMap<i32, TypeRecord>,
}

impl Page {
    fn parse(bytes: Vec<u8>) -> Result<Self, String> {
        let (header, body) = bytes.split_first_chunk::<8>().ok_or("missing header")?;
        let types_len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        let rows_len = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        let (csv, body) = body
            .split_at_checked(types_len)
            .ok_or("truncated types table")?;
        let (rows, groups) = body
            .split_at_checked(rows_len)
            .ok_or("truncated service rows")?;
        let (indices, tail) = groups.as_chunks::<4>();
        if !rows.len().is_multiple_of(20)
            || !tail.is_empty()
            || indices
                .iter()
                .any(|i| u32::from_le_bytes(*i) as usize >= rows.len() / 20)
        {
            return Err("invalid service index".into());
        }
        let types = index::parse_types(csv)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|t| (t.type_cd, t))
            .collect();
        Ok(Self {
            bytes,
            rows_start: 8 + types_len,
            groups_start: 8 + types_len + rows_len,
            types,
        })
    }

    fn table(&self) -> ServiceTable<'_> {
        ServiceTable {
            rows: self.bytes[self.rows_start..self.groups_start]
                .as_chunks::<20>()
                .0,
            groups: self.bytes[self.groups_start..].as_chunks::<4>().0,
        }
    }
}

#[derive(Default)]
pub(crate) struct Services {
    pages: HashMap<i32, Arc<Page>>,
}

impl Services {
    pub fn by_station(&self, id: i32) -> impl Iterator<Item = SstRecord> + '_ {
        let page = if self.pages.is_empty() {
            None
        } else {
            index::station_by_cd(id)
                .and_then(|s| page_for(LINE_PAGES, s.line_cd))
                .and_then(|p| self.pages.get(&p))
        };
        page.map(|p| p.table())
            .unwrap_or(index::embedded_services())
            .by_station(id)
    }

    pub fn by_group(&self, id: i32) -> impl Iterator<Item = SstRecord> + '_ {
        let page = page_for(GROUP_PAGES, id).and_then(|p| self.pages.get(&p));
        page.map(|p| p.table())
            .unwrap_or(index::embedded_services())
            .by_group(id)
    }

    pub fn type_by_cd(&self, id: i32) -> Option<&TypeRecord> {
        index::type_by_cd(id).or_else(|| self.pages.values().find_map(|p| p.types.get(&id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_preserves_station_membership_and_public_stop_order() {
        let csv = b"id,type_cd,type_name\n27,37,City bus\n";
        // The file is sorted by station. Group 51 visits station 62 first.
        let rows = [
            [61i32, 37, 51, 0, 120],
            [61, 37, 52, 1, 122],
            [62, 37, 51, 0, 116],
        ];
        let mut bytes = Vec::new();
        bytes.extend((csv.len() as u32).to_le_bytes());
        bytes.extend(60u32.to_le_bytes());
        bytes.extend(csv);
        bytes.extend(rows.into_iter().flatten().flat_map(i32::to_le_bytes));
        bytes.extend([2u32, 0, 1].into_iter().flat_map(u32::to_le_bytes));
        let page = Page::parse(bytes.clone()).unwrap();
        assert_eq!(page.types[&37].id, 27);
        assert_eq!(
            page.table()
                .by_station(61)
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [120, 122]
        );
        assert_eq!(
            page.table()
                .by_group(51)
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [116, 120]
        );
        assert_eq!(page.table().by_group(52).next().unwrap().pass, Some(1));
        assert!(page.table().by_group(99).next().is_none());
        bytes.pop();
        assert!(Page::parse(bytes).is_err());
    }
}
