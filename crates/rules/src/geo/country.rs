//! The country a GEOIP condition names, in whichever file the config reads countries from.

use std::io::{Read, Seek};
use std::net::IpAddr;
use std::sync::Arc;

use arc_swap::ArcSwap;
use concord_common::addr::{is_lan, unmap};
use concord_common::budget::DEFAULT_GEO_LIMIT;
use concord_common::cidr::IpCidrSet;

use super::dat::{self, DatError};
use super::mmdb::IpDb;
use super::slots::{Category, Slot};
use super::{GeoError, GeoFile};

pub struct MmdbSlot(pub(super) ArcSwap<IpDb>);

impl MmdbSlot {
    pub(super) fn codes(&self, ip: IpAddr) -> Vec<String> {
        let mut codes = Vec::new();
        self.0.load().any_code(unmap(ip), |code| {
            codes.push(code.to_string());
            false
        });
        codes
    }
}

pub enum Country {
    Lan,
    Mmdb {
        code: Box<str>,
        db: Arc<MmdbSlot>,
    },
    Dat {
        /// A `!` before the code takes the addresses outside it.
        spec: Box<str>,
        ranges: Arc<Slot<IpCidrSet>>,
    },
}

impl Country {
    /// `codes` keeps what is known of `ip` from one condition to the next: all the codes the mmdb
    /// holds for it, or those of the dat that have matched.
    pub fn matches(&self, ip: IpAddr, codes: &mut Option<Vec<String>>) -> bool {
        match self {
            Country::Lan => is_lan(ip),
            Country::Mmdb { code, db } => codes
                .get_or_insert_with(|| db.codes(ip))
                .iter()
                .any(|held| **held == **code),
            Country::Dat { spec, ranges } => {
                let matched = ranges.load().contains(unmap(ip)) != spec.starts_with('!');
                if matched {
                    let codes = codes.get_or_insert_default();
                    if !codes.iter().any(|held| **held == **spec) {
                        codes.push(spec.to_string());
                    }
                }
                matched
            }
        }
    }
}

impl Category for IpCidrSet {
    const FILE: GeoFile = GeoFile::GeoIp;

    fn check(file: &mut (impl Read + Seek)) -> Result<(), GeoError> {
        dat::check_ranges(file, DEFAULT_GEO_LIMIT).map_err(damaged)
    }

    fn read<R: Read + Seek>(
        code: &str,
        file: &str,
        open: impl FnOnce() -> Result<R, GeoError>,
    ) -> Result<Self, GeoError> {
        if code.is_empty() {
            return Err(GeoError::Load(
                "country code could not be empty".to_string(),
            ));
        }
        dat::load_ranges(open()?, code, DEFAULT_GEO_LIMIT).map_err(|err| match err {
            DatError::CodeNotFound => GeoError::UnknownCountry {
                code: code.to_string(),
                file: file.to_string(),
            },
            err if err.is_damage() => damaged(err),
            source => GeoError::Decode {
                file: file.to_string(),
                source: Arc::new(source),
            },
        })
    }

    fn heap_bytes(&self) -> usize {
        IpCidrSet::heap_bytes(self)
    }
}

fn damaged(source: DatError) -> GeoError {
    GeoError::InvalidDat {
        file: GeoFile::GeoIp,
        source: Arc::new(source),
    }
}
