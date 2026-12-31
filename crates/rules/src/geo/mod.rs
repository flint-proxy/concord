//! A missing file is [`GeoError::Missing`] from `ensure` and `site_slot`
//! (where mihomo downloads it); until loaded, rules that need it do not match.

mod country;
pub(crate) mod dat;
mod mmdb;
mod regexes;
mod slots;

use std::fmt;
use std::io::{Read, Seek};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::{ArcSwap, ArcSwapOption};
use concord_common::addr::unmap;
use concord_common::budget::DEFAULT_GEO_LIMIT;
use concord_common::cidr::IpCidrSet;

pub use country::{Country, MmdbSlot};
pub use dat::{DatError, SiteMatcher};
pub use mmdb::AsnRecord;
pub use slots::Slot;

use dat::MatchPolarity;
use mmdb::{AsnDb, IpDb, Source};
use slots::{Category, Slots};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GeoFile {
    Mmdb,
    /// `GeoIP.dat`, which GEOIP reads in place of the mmdb under `geodata-mode`.
    GeoIp,
    Asn,
    GeoSite,
}

impl GeoFile {
    pub const ALL: [GeoFile; 4] = [
        GeoFile::Mmdb,
        GeoFile::GeoIp,
        GeoFile::Asn,
        GeoFile::GeoSite,
    ];

    /// What a config under this `geodata-mode` reads.
    pub fn read_by(geodata_mode: bool) -> [GeoFile; 3] {
        let countries = match geodata_mode {
            true => GeoFile::GeoIp,
            false => GeoFile::Mmdb,
        };
        [countries, GeoFile::Asn, GeoFile::GeoSite]
    }

    /// The name the control surface and events use.
    pub fn kind(self) -> &'static str {
        match self {
            GeoFile::Mmdb => "MMDB",
            GeoFile::GeoIp => "GEOIP",
            GeoFile::Asn => "ASN",
            GeoFile::GeoSite => "GEOSITE",
        }
    }

    pub fn from_kind(kind: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|file| file.kind() == kind)
    }

    /// As mihomo's update errors name it.
    pub fn label(self) -> &'static str {
        match self {
            GeoFile::Mmdb | GeoFile::Asn => self.kind(),
            GeoFile::GeoIp => "GeoIP",
            GeoFile::GeoSite => "GeoSite",
        }
    }

    fn candidates(self) -> &'static [&'static str] {
        match self {
            GeoFile::Mmdb => &["Country.mmdb", "geoip.db", "geoip.metadb", "GEOIP.metadb"],
            GeoFile::GeoIp => &["GeoIP.dat"],
            GeoFile::Asn => &["ASN.mmdb"],
            GeoFile::GeoSite => &["GeoSite.dat", "GEOSITE.dat"],
        }
    }

    fn default_name(self) -> &'static str {
        match self {
            GeoFile::Mmdb => "geoip.metadb",
            GeoFile::GeoIp => "GeoIP.dat",
            GeoFile::Asn => "ASN.mmdb",
            GeoFile::GeoSite => "GeoSite.dat",
        }
    }
}

impl fmt::Display for GeoFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GeoFile::Mmdb => "MMDB",
            file => file.default_name(),
        })
    }
}

#[derive(Clone, Debug)]
pub enum GeoError {
    Missing {
        file: GeoFile,
        path: PathBuf,
    },
    InvalidMmdb {
        file: GeoFile,
        source: Arc<dyn std::error::Error + Send + Sync>,
    },
    InvalidDat {
        file: GeoFile,
        source: Arc<DatError>,
    },
    UnknownCountry {
        code: String,
        file: String,
    },
    Load(String),
    Decode {
        file: String,
        source: Arc<DatError>,
    },
}

impl GeoError {
    /// Returns the corrupted geo file to replace when an error signals an invalid database.
    pub fn invalid_file(&self) -> Option<GeoFile> {
        match self {
            GeoError::InvalidMmdb { file, .. } | GeoError::InvalidDat { file, .. } => Some(*file),
            GeoError::Missing { .. }
            | GeoError::UnknownCountry { .. }
            | GeoError::Load(_)
            | GeoError::Decode { .. } => None,
        }
    }
}

impl fmt::Display for GeoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GeoError::Missing { file, path } => write!(f, "can't find {file}: {}", path.display()),
            GeoError::InvalidMmdb { file, source } => write!(f, "{file} invalid: {source}"),
            GeoError::InvalidDat { file, source } => write!(f, "{file} invalid: {source}"),
            GeoError::UnknownCountry { code, file } => {
                write!(f, "country code {code} not found in {file}")
            }
            GeoError::Load(message) => f.write_str(message),
            GeoError::Decode { file, source } => {
                write!(
                    f,
                    "failed to decode geodata file: {file}, base error: {source}"
                )
            }
        }
    }
}

impl std::error::Error for GeoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            GeoError::InvalidMmdb { source, .. } => Some(source.as_ref()),
            GeoError::InvalidDat { source, .. } | GeoError::Decode { source, .. } => {
                Some(source.as_ref())
            }
            GeoError::Missing { .. } | GeoError::UnknownCountry { .. } | GeoError::Load(_) => None,
        }
    }
}

pub type SiteSlot = Slot<SiteMatcher>;

impl SiteSlot {
    pub fn matches(&self, host: &str) -> bool {
        self.load().matches(host)
    }
}

/// Single file-opening strategy for [`GeoStore`], covering both streaming file handles
/// (`GeoSite.dat`, `GeoIP.dat`) and bounded byte/mapping opens (`MMDB`/`ASN`).
pub trait GeoOpener: Send + Sync {
    fn open_file(&self, path: &Path) -> std::io::Result<std::fs::File> {
        std::fs::File::open(path)
    }

    fn open_bytes(&self, path: &Path) -> std::io::Result<Box<dyn AsRef<[u8]> + Send + Sync>> {
        let mut file = self.open_file(path)?;
        concord_common::budget::read_to_vec_bounded(&mut file, DEFAULT_GEO_LIMIT)
            .map(|bytes| Box::new(bytes) as Box<dyn AsRef<[u8]> + Send + Sync>)
    }
}

struct DefaultGeoOpener;

impl GeoOpener for DefaultGeoOpener {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GeoMemory {
    /// Of the mmdb, or of the ranges in use from `GeoIP.dat`.
    pub ip_source_bytes: Option<usize>,
    pub asn_source_bytes: Option<usize>,
    pub sites: Option<(usize, u64)>,
}

pub struct GeoStore {
    opener: ArcSwap<Arc<dyn GeoOpener>>,
    dir: ArcSwap<PathBuf>,
    mmdb: ArcSwapOption<MmdbSlot>,
    asn: ArcSwapOption<AsnDb>,
    countries: Slots<IpCidrSet>,
    sites: Slots<SiteMatcher>,
}

impl GeoStore {
    pub fn memory_usage(&self) -> GeoMemory {
        let mmdb = self.mmdb.load();
        let mmdb = mmdb.as_ref().map(|slot| slot.0.load().source_bytes);
        let ranges = || {
            let (count, bytes) = self.countries.memory()?;
            (count > 0).then(|| usize::try_from(bytes).ok()).flatten()
        };
        GeoMemory {
            ip_source_bytes: mmdb.or_else(ranges),
            asn_source_bytes: self.asn.load().as_ref().map(|db| db.source_bytes),
            sites: self.sites.memory(),
        }
    }

    pub fn new(dir: impl Into<PathBuf>) -> GeoStore {
        let default: Arc<dyn GeoOpener> = Arc::new(DefaultGeoOpener);
        GeoStore {
            opener: ArcSwap::from_pointee(default),
            dir: ArcSwap::from_pointee(dir.into()),
            mmdb: ArcSwapOption::empty(),
            asn: ArcSwapOption::empty(),
            countries: Slots::default(),
            sites: Slots::default(),
        }
    }

    /// How database files are opened; the default opens via `std::fs::File` and reads boundedly.
    pub fn with_opener(self, opener: impl GeoOpener + 'static) -> GeoStore {
        self.set_opener(opener);
        self
    }

    pub fn set_opener(&self, opener: impl GeoOpener + 'static) {
        let opener: Arc<dyn GeoOpener> = Arc::new(opener);
        self.opener.store(Arc::new(opener));
    }

    /// The store outlives configs, and the home directory arrives after it exists.
    pub fn set_dir(&self, dir: impl Into<PathBuf>) {
        self.dir.store(Arc::new(dir.into()));
    }

    pub fn path(&self, file: GeoFile) -> PathBuf {
        let dir = self.dir.load_full();
        let mut names: Vec<String> = std::fs::read_dir(dir.as_path())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| !kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        names.sort();
        let found = names.into_iter().find(|name| {
            file.candidates()
                .iter()
                .any(|known| known.eq_ignore_ascii_case(name))
        });
        dir.join(found.as_deref().unwrap_or(file.default_name()))
    }

    fn existing(&self, file: GeoFile) -> Result<PathBuf, GeoError> {
        let path = self.path(file);
        if path.is_file() {
            Ok(path)
        } else {
            Err(GeoError::Missing { file, path })
        }
    }

    /// Validates a downloaded MMDB or ASN database before it replaces a file in use.
    pub fn validate_mmdb(file: GeoFile, bytes: &[u8]) -> Result<(), GeoError> {
        IpDb::validate(bytes).map_err(|message| mmdb::invalid(file, message))
    }

    /// Puts `candidate` in place of a `.dat` file through `replace` once every category in use is
    /// built from it.
    pub fn replace_dat<R: Read + Seek, E>(
        &self,
        file: GeoFile,
        candidate: R,
        replace: impl FnOnce() -> Result<(), E>,
    ) -> Result<Result<(), E>, GeoError> {
        match file {
            GeoFile::GeoIp => self.countries.replace(candidate, replace),
            _ => self.sites.replace(candidate, replace),
        }
    }

    /// Whether anything has asked for this resource, so it is worth keeping fresh.
    pub fn in_use(&self, file: GeoFile) -> bool {
        match file {
            GeoFile::Mmdb => self.mmdb.load().is_some(),
            GeoFile::Asn => self.asn.load().is_some(),
            GeoFile::GeoIp => self.countries.in_use(),
            GeoFile::GeoSite => self.sites.in_use(),
        }
    }

    pub fn reload(&self, file: GeoFile) -> Result<(), GeoError> {
        match file {
            GeoFile::Mmdb => {
                let path = self.existing(file)?;
                let source = self.open_source(&path, file)?;
                let db = IpDb::from_source(source).map_err(|m| mmdb::invalid(file, m))?;
                let db = Arc::new(db);
                self.mmdb.rcu(|slot| {
                    let new = || Arc::new(MmdbSlot(ArcSwap::new(db.clone())));
                    Some(slot.clone().unwrap_or_else(new))
                });
                if let Some(slot) = &*self.mmdb.load() {
                    slot.0.store(db);
                }
                Ok(())
            }
            GeoFile::Asn => {
                let path = self.existing(file)?;
                let source = self.open_source(&path, file)?;
                let db = AsnDb::from_source(source).map_err(|m| mmdb::invalid(file, m))?;
                self.asn.store(Some(Arc::new(db)));
                Ok(())
            }
            GeoFile::GeoIp => self.countries.reload(|| self.open_dat(file)),
            GeoFile::GeoSite => self.sites.reload(|| self.open_dat(file)),
        }
    }

    /// Lets go of the mmdb, for a config that reads `GeoIP.dat`; what still matches with it keeps
    /// it until then.
    pub fn release_mmdb(&self) {
        self.mmdb.store(None);
    }

    fn open_source(&self, path: &Path, file: GeoFile) -> Result<Source, GeoError> {
        (**self.opener.load())
            .open_bytes(path)
            .map(Source::new)
            .map_err(|err| mmdb::invalid_io(file, err))
    }

    pub fn ensure(&self, file: GeoFile) -> Result<(), GeoError> {
        let loaded = match file {
            GeoFile::Mmdb => self.mmdb.load().is_some(),
            GeoFile::Asn => self.asn.load().is_some(),
            GeoFile::GeoIp | GeoFile::GeoSite => {
                self.existing(file)?;
                return Ok(());
            }
        };
        if loaded { Ok(()) } else { self.reload(file) }
    }

    pub fn country(&self, name: &str, geodata_mode: bool) -> Result<Country, GeoError> {
        let name = name.to_lowercase();
        if name == "lan" {
            return Ok(Country::Lan);
        }
        if geodata_mode {
            let code = name.strip_prefix('!').unwrap_or(&name).to_string();
            let ranges = self.category(&self.countries, code)?;
            return Ok(Country::Dat {
                spec: name.into(),
                ranges,
            });
        }
        self.ensure(GeoFile::Mmdb)?;
        let missing = || GeoError::Missing {
            file: GeoFile::Mmdb,
            path: self.path(GeoFile::Mmdb),
        };
        Ok(Country::Mmdb {
            code: name.into(),
            db: self.mmdb.load_full().ok_or_else(missing)?,
        })
    }

    pub fn has_asn(&self) -> bool {
        self.asn.load().is_some()
    }

    pub fn asn(&self, ip: IpAddr) -> Option<AsnRecord> {
        let ip = unmap(ip);
        self.asn.load().as_ref().and_then(|db| db.lookup(ip))
    }

    pub fn site_slot(&self, code: &str) -> Result<Arc<SiteSlot>, GeoError> {
        self.category(&self.sites, code.to_lowercase())
    }

    fn category<C: Category>(
        &self,
        slots: &Slots<C>,
        spec: String,
    ) -> Result<Arc<Slot<C>>, GeoError> {
        let path = self.path(C::FILE);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        slots.get(spec, name, || self.open_dat(C::FILE))
    }

    fn open_dat(&self, file: GeoFile) -> Result<std::fs::File, GeoError> {
        let path = self.existing(file)?;
        (**self.opener.load())
            .open_file(&path)
            .map_err(|err| decode_error(&path, &format!("failed to open file: {err}")))
    }
}

impl Category for SiteMatcher {
    const FILE: GeoFile = GeoFile::GeoSite;

    fn check(file: &mut (impl Read + Seek)) -> Result<(), GeoError> {
        dat::validate_site_reader(file, "cn", DEFAULT_GEO_LIMIT).map_err(|err| {
            GeoError::InvalidDat {
                file: Self::FILE,
                source: Arc::new(err),
            }
        })
    }

    fn read<R: Read + Seek>(
        spec: &str,
        file: &str,
        open: impl FnOnce() -> Result<R, GeoError>,
    ) -> Result<Self, GeoError> {
        let (polarity, spec) = match spec.strip_prefix('!') {
            Some(rest) => (MatchPolarity::Negated, rest),
            None => (MatchPolarity::Positive, spec),
        };
        if spec.is_empty() {
            return Err(GeoError::Load(
                "country code could not be empty".to_string(),
            ));
        }
        let mut parts = spec.split('@');
        let list = parts.next().unwrap_or_default().trim();
        let attrs: Vec<String> = parts
            .map(|attr| attr.trim().to_lowercase())
            .filter(|attr| !attr.is_empty())
            .collect();
        if list.is_empty() {
            return Err(GeoError::Load(format!("empty listname in rule: {spec}")));
        }
        dat::load_site_file(open()?, list, &attrs, polarity, DEFAULT_GEO_LIMIT).map_err(|source| {
            GeoError::Decode {
                file: file.to_string(),
                source: Arc::new(source),
            }
        })
    }

    fn heap_bytes(&self) -> usize {
        SiteMatcher::heap_bytes(self)
    }
}

fn decode_error(path: &Path, base: &str) -> GeoError {
    GeoError::Load(format!(
        "failed to decode geodata file: {}, base error: {base}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
    ))
}

#[cfg(test)]
pub(crate) mod test_mmdb;
#[cfg(test)]
mod tests;
