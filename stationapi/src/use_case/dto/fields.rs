//! Requested output fields. Non-GraphQL callers retain the complete DTO.
use std::{collections::BTreeMap, sync::Arc};

use super::tts::to_tts_segments;
use crate::{domain::ipa::IpaResult, model::TtsSegment};

#[derive(Clone, Default)]
pub enum Fields {
    #[default]
    All,
    Selected(BTreeMap<String, Fields>),
}

impl Fields {
    pub const EMPTY: Self = Self::Selected(BTreeMap::new());

    pub fn include(&mut self, name: &str) -> &mut Self {
        match self {
            Self::All => self,
            Self::Selected(fields) => fields.entry(name.to_owned()).or_insert(Self::EMPTY),
        }
    }

    pub fn has(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Selected(fields) => fields.contains_key(name),
        }
    }

    pub fn child(&self, name: &str) -> &Self {
        match self {
            Self::All => self,
            Self::Selected(fields) => {
                static EMPTY: Fields = Fields::EMPTY;
                fields.get(name).unwrap_or(&EMPTY)
            }
        }
    }

    pub fn pronunciation(
        &self,
        compute: impl FnOnce() -> Arc<IpaResult>,
    ) -> (Option<String>, Option<String>, Vec<TtsSegment>) {
        if !(self.has("nameIpa") || self.has("nameRomanIpa") || self.has("nameTtsSegments")) {
            return Default::default();
        }
        let ipa = compute();
        (
            self.has("nameIpa").then(|| ipa.name_ipa.clone()).flatten(),
            self.has("nameRomanIpa")
                .then(|| ipa.name_roman_ipa.clone())
                .flatten(),
            if self.has("nameTtsSegments") {
                to_tts_segments(&ipa.tts_segments)
            } else {
                vec![]
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Fields;
    #[test]
    fn a_sibling_pronunciation_field_does_not_compute_ipa_for_this_node() {
        let mut fields = Fields::EMPTY;
        fields.include("line").include("nameRomanIpa");
        let value = fields.pronunciation(|| panic!("no pronunciation requested on the station"));
        assert_eq!(value, (None, None, vec![]));
        assert!(fields.child("line").has("nameRomanIpa"));
    }
}
