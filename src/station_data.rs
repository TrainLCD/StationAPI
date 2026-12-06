//! Fixed-width station tables shared by the data packer and the Worker.
//! The packer writes these in the target's byte order. Pod rejects any padding.
use bytemuck::{Pod, Zeroable};

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub struct StationRecord {
    pub station_cd: i32,
    pub line_cd: i32,
    pub e_sort: i32,
    pub place: u32,
    pub first_group: i32,
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub struct StationPlace {
    pub lat: f64,
    pub lon: f64,
    pub station_g_cd: i32,
    pub pref_cd: i32,
    pub e_status: i32,
    pub transport: i32,
    pub name: StationText,
    pub name_set: u32,
    pub platform_code: StationText,
    pub details: u32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Pod, Zeroable)]
#[repr(transparent)]
pub struct StationText(pub u32);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Pod, Zeroable)]
#[repr(C)]
pub struct StationDetails {
    pub station_number1: StationText,
    pub station_number2: StationText,
    pub station_number3: StationText,
    pub station_number4: StationText,
    pub three_letter_code: StationText,
    pub postal_code: StationText,
    pub address: StationText,
    pub opened_at: StationText,
    pub closed_at: StationText,
}

/// Fixed 0.05-degree cells shared by the packer and the spatial queries.
pub fn cell_index(degrees: f64) -> i32 {
    (degrees / 0.05).floor() as i32
}

pub fn indexable_coords(lat: f64, lon: f64) -> bool {
    lat.abs() <= 90.0 && lon.abs() <= 180.0
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub struct GridCell {
    pub lat: i32,
    pub lon: i32,
    pub start: u32,
}

#[derive(Clone, Copy, Default, Pod, Zeroable)]
#[repr(C)]
pub struct GridBounds {
    pub min_lat: i32,
    pub max_lat: i32,
    pub min_lon: i32,
    pub max_lon: i32,
}
