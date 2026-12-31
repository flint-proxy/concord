//! `GeoSite.dat` and `GeoIP.dat`: v2ray protobuf lists, read one category at a time.

use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::net::IpAddr;

use aho_corasick::AhoCorasick;
use concord_common::budget::{BudgetExceeded, check_slice_len};
use concord_common::cidr::{IpCidrSet, width};
use prost::Message as _;

use super::regexes::SiteRegexes;
use crate::domain_set::{DomainSet, DomainSetBuilder};

#[derive(Debug, thiserror::Error)]
pub enum DatError {
    #[error("failed to read bytes")]
    Read(#[source] io::Error),
    #[error("failed to read expected length of bytes")]
    ShortRead(#[source] io::Error),
    #[error("invalid geodata file")]
    Invalid,
    #[error("invalid geodata varint length")]
    InvalidVarint,
    #[error("code not found")]
    CodeNotFound,
    #[error("unsupported domain type {0}")]
    UnsupportedDomainType(i32),
    #[error("{0}")]
    Budget(
        #[source]
        #[from]
        BudgetExceeded,
    ),
    #[error("{category} record {record}: invalid {field}: {reason}")]
    Record {
        category: String,
        record: usize,
        field: &'static str,
        reason: String,
    },
}

/// The longest DNS name, far past any category of the lists in use: a damaged file could otherwise
/// have a whole router's memory taken for one name.
const LONGEST_CODE: u64 = 253;

impl DatError {
    /// Whether the file is not what its name says, and another download may be.
    pub(super) fn is_damage(&self) -> bool {
        matches!(
            self,
            DatError::Invalid | DatError::InvalidVarint | DatError::ShortRead(_)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MatchPolarity {
    Positive,
    Negated,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Attribute {
    #[prost(string, tag = "1")]
    key: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Domain {
    #[prost(int32, tag = "1")]
    kind: i32,
    #[prost(string, tag = "2")]
    value: String,
    #[prost(message, repeated, tag = "3")]
    attribute: Vec<Attribute>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct GeoSiteEntry {
    #[prost(string, tag = "1")]
    country_code: String,
    #[prost(message, repeated, tag = "2")]
    domain: Vec<Domain>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Cidr {
    #[prost(bytes = "vec", tag = "1")]
    ip: Vec<u8>,
    #[prost(uint32, tag = "2")]
    prefix: u32,
}

const KIND_PLAIN: i32 = 0;
const KIND_REGEX: i32 = 1;
const KIND_DOMAIN: i32 = 2;
const KIND_FULL: i32 = 3;
const READ_BUFFER: usize = 16 * 1024;

/// Streams past the other categories and reads only the wanted one into memory.
pub(crate) fn load_site_file<R: Read + Seek>(
    file: R,
    code: &str,
    attrs: &[String],
    polarity: MatchPolarity,
    limit: u64,
) -> Result<SiteMatcher, DatError> {
    let mut acc = SiteAccumulator::new(attrs, polarity);
    for (index, domain) in read_entry(file, code, limit)?
        .domain
        .into_iter()
        .enumerate()
    {
        acc.push(code, index + 1, domain)?;
    }
    Ok(acc.finish())
}

/// Validates that `code` exists and its domain records decode within `limit`, without mapping or
/// loading the entire database onto the heap.
pub(crate) fn validate_site_reader<R: Read + Seek>(
    reader: R,
    code: &str,
    limit: u64,
) -> Result<(), DatError> {
    for domain in read_entry(reader, code, limit)?.domain {
        if !matches!(
            domain.kind,
            KIND_PLAIN | KIND_REGEX | KIND_DOMAIN | KIND_FULL
        ) {
            return Err(DatError::UnsupportedDomainType(domain.kind));
        }
    }
    Ok(())
}

fn read_entry<R: Read + Seek>(reader: R, code: &str, limit: u64) -> Result<GeoSiteEntry, DatError> {
    let mut entries = Entries::open(reader, limit)?;
    let entry = entries.find(code)?;
    let length = entry.end - entry.start;
    entries.reader.move_to(entry.start)?;
    let mut body = Vec::new();
    (&mut entries.reader)
        .take(length)
        .read_to_end(&mut body)
        .map_err(DatError::ShortRead)?;
    // A prefix that ends between fields would decode as the whole category.
    if body.len() as u64 != length {
        return Err(DatError::ShortRead(io::ErrorKind::UnexpectedEof.into()));
    }
    GeoSiteEntry::decode(body.as_slice()).map_err(|_| DatError::Invalid)
}

/// The addresses of one category of `GeoIP.dat`. Its `reverse_match` is left unread, as in mihomo.
pub(super) fn load_ranges<R: Read + Seek>(
    file: R,
    code: &str,
    limit: u64,
) -> Result<IpCidrSet, DatError> {
    let mut entries = Entries::open(file, limit)?;
    let entry = entries.find(code)?;
    let mut set = IpCidrSet::new();
    entries.each_cidr(&entry, |record, cidr| {
        let invalid = |field, reason| DatError::Record {
            category: code.to_owned(),
            record,
            field,
            reason,
        };
        let addr = if let Ok(v4) = <[u8; 4]>::try_from(cidr.ip.as_slice()) {
            IpAddr::from(v4)
        } else if let Ok(v6) = <[u8; 16]>::try_from(cidr.ip.as_slice()) {
            IpAddr::from(v6)
        } else {
            return Err(invalid("IP", format!("{} bytes long", cidr.ip.len())));
        };
        match u8::try_from(cidr.prefix) {
            Ok(bits) if bits <= width(addr) => set.add_prefix(addr, bits),
            _ => return Err(invalid("Prefix", format!("{addr}/{}", cidr.prefix))),
        }
        Ok(())
    })?;
    set.merge();
    set.shrink_to_fit();
    Ok(set)
}

/// Reads every category through, as mihomo does before it takes a `GeoIP.dat`.
pub(super) fn check_ranges<R: Read + Seek>(file: R, limit: u64) -> Result<(), DatError> {
    let mut entries = Entries::open(file, limit)?;
    while let Some(entry) = entries.next()? {
        entries.each_cidr(&entry, |_, _| Ok(()))?;
    }
    Ok(())
}

/// Counts where it is: `stream_position` is a seek system call for every category passed over.
struct Cursor<R> {
    inner: BufReader<R>,
    at: u64,
}

impl<R: Read> Read for Cursor<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.at += read as u64;
        Ok(read)
    }
}

impl<R: Read + Seek> Cursor<R> {
    fn move_to(&mut self, to: u64) -> Result<(), DatError> {
        let by = i64::try_from(i128::from(to) - i128::from(self.at));
        self.inner
            .seek_relative(by.map_err(|_| DatError::Invalid)?)
            .map_err(DatError::Read)?;
        self.at = to;
        Ok(())
    }
}

struct Entry {
    /// In lowercase.
    code: String,
    start: u64,
    end: u64,
}

/// The categories of a file in the order it holds them.
struct Entries<R> {
    reader: Cursor<R>,
    limit: u64,
    next: u64,
    end: u64,
}

impl<R: Read + Seek> Entries<R> {
    fn open(reader: R, limit: u64) -> Result<Self, DatError> {
        let mut inner = BufReader::with_capacity(READ_BUFFER, reader);
        let start = inner.stream_position().map_err(DatError::Read)?;
        let end = inner.seek(SeekFrom::End(0)).map_err(DatError::Read)?;
        let total = end.saturating_sub(start);
        if total == 0 {
            return Err(DatError::Invalid);
        }
        if total > limit {
            return Err(DatError::Budget(BudgetExceeded {
                limit,
                attempted: total,
            }));
        }
        inner.seek(SeekFrom::Start(start)).map_err(DatError::Read)?;
        Ok(Entries {
            reader: Cursor { inner, at: start },
            limit,
            next: start,
            end,
        })
    }

    fn next(&mut self) -> Result<Option<Entry>, DatError> {
        self.reader.move_to(self.next)?;
        let mut tag = [0u8; 1];
        match self.reader.read(&mut tag) {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(err) => return Err(DatError::Read(err)),
        }
        if tag[0] != 10 {
            return Err(DatError::Invalid);
        }
        let length = read_varint(&mut self.reader)?;
        let start = self.reader.at;
        if length > self.end.saturating_sub(start) {
            return Err(DatError::Invalid);
        }
        self.next = start + length;
        self.reader
            .read_exact(&mut tag)
            .map_err(DatError::ShortRead)?;
        if tag[0] != 10 {
            return Err(DatError::Invalid);
        }
        let code_len = read_varint(&mut self.reader)?;
        if self
            .next
            .checked_sub(self.reader.at)
            .is_none_or(|rest| code_len > rest)
        {
            return Err(DatError::Invalid);
        }
        if code_len > LONGEST_CODE {
            return Err(DatError::Invalid);
        }
        let mut name = vec![0u8; check_slice_len(code_len, self.limit)?];
        self.reader
            .read_exact(&mut name)
            .map_err(DatError::ShortRead)?;
        Ok(Some(Entry {
            code: String::from_utf8_lossy(&name).to_lowercase(),
            start,
            end: self.next,
        }))
    }

    fn find(&mut self, code: &str) -> Result<Entry, DatError> {
        let wanted = code.to_lowercase();
        while let Some(entry) = self.next()? {
            if entry.code == wanted {
                return Ok(entry);
            }
        }
        Err(DatError::CodeNotFound)
    }

    /// Hands over the prefixes of a `GeoIP.dat` category one at a time, counted from 1.
    fn each_cidr(
        &mut self,
        entry: &Entry,
        mut each: impl FnMut(usize, &Cidr) -> Result<(), DatError>,
    ) -> Result<(), DatError> {
        self.reader.move_to(entry.start)?;
        let limit = self.limit;
        let mut body = (&mut self.reader).take(entry.end - entry.start);
        let (mut field, mut cidr, mut record) = (Vec::new(), Cidr::default(), 0);
        while body.limit() > 0 {
            let key = read_varint(&mut body)?;
            let length = match (key >> 3, key & 7) {
                (0, _) | (1 | 2, 0 | 1 | 5) => return Err(DatError::Invalid),
                (_, 0) => {
                    read_varint(&mut body)?;
                    continue;
                }
                (_, 1) => 8,
                (_, 2) => read_varint(&mut body)?,
                (_, 5) => 4,
                _ => return Err(DatError::Invalid),
            };
            if length > body.limit() {
                return Err(DatError::Invalid);
            }
            if key >> 3 != 2 {
                let skipped = io::copy(&mut (&mut body).take(length), &mut io::sink());
                if skipped.map_err(DatError::Read)? < length {
                    return Err(DatError::Invalid);
                }
                continue;
            }
            field.resize(check_slice_len(length, limit)?, 0);
            body.read_exact(&mut field).map_err(DatError::ShortRead)?;
            cidr.clear();
            cidr.merge(field.as_slice())
                .map_err(|_| DatError::Invalid)?;
            record += 1;
            each(record, &cidr)?;
        }
        Ok(())
    }
}

fn read_varint<R: Read>(reader: &mut R) -> Result<u64, DatError> {
    let mut buf = [0u8; 10];
    for (idx, slot) in buf.iter_mut().enumerate() {
        reader
            .read_exact(std::slice::from_mut(slot))
            .map_err(DatError::ShortRead)?;
        if *slot < 0x80 {
            let mut read = buf.get(..=idx).unwrap_or_default();
            return prost::encoding::decode_varint(&mut read).map_err(|_| DatError::InvalidVarint);
        }
    }
    Err(DatError::InvalidVarint)
}

#[cfg(test)]
fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

struct SiteAccumulator<'a> {
    attrs: &'a [String],
    polarity: MatchPolarity,
    builder: DomainSetBuilder,
    plain: Vec<Box<str>>,
    regexes: SiteRegexes,
}

impl<'a> SiteAccumulator<'a> {
    fn new(attrs: &'a [String], polarity: MatchPolarity) -> Self {
        SiteAccumulator {
            attrs,
            polarity,
            builder: DomainSetBuilder::new(),
            plain: Vec::new(),
            regexes: SiteRegexes::default(),
        }
    }

    fn push(&mut self, category: &str, record: usize, domain: Domain) -> Result<(), DatError> {
        if !self.attrs.iter().all(|want| {
            domain
                .attribute
                .iter()
                .any(|have| have.key.to_lowercase() == *want)
        }) {
            return Ok(());
        }
        let invalid = |field, reason| DatError::Record {
            category: category.to_owned(),
            record,
            field,
            reason,
        };
        match domain.kind {
            KIND_PLAIN => self.plain.push(domain.value.into_boxed_str()),
            KIND_REGEX => self
                .regexes
                .push(&domain.value)
                .map_err(|err| invalid("Regex", format!("{:?}: {err}", domain.value)))?,
            KIND_DOMAIN => self
                .builder
                .insert(&["+.", &domain.value].concat())
                .map_err(|err| invalid("Domain", format!("{:?}: {}", domain.value, err.reason)))?,
            KIND_FULL => self
                .builder
                .insert(&domain.value)
                .map_err(|err| invalid("Full", format!("{:?}: {}", domain.value, err.reason)))?,
            other => return Err(DatError::UnsupportedDomainType(other)),
        }
        Ok(())
    }

    fn finish(self) -> SiteMatcher {
        let plain_index = (self.plain.len() > 8)
            .then(|| AhoCorasick::new(self.plain.iter().map(|p| p.as_bytes())).ok())
            .flatten();
        let plain_bytes = self.plain.capacity() * size_of::<Box<str>>()
            + self.plain.iter().map(|s| s.len()).sum::<usize>();
        SiteMatcher {
            plain_bytes,
            set: self.builder.build(),
            plain: self.plain,
            plain_index,
            regexes: self.regexes,
            polarity: self.polarity,
        }
    }
}

/// One category of `GeoSite.dat`, ready to match host names.
#[derive(Debug)]
pub struct SiteMatcher {
    plain_bytes: usize,
    set: Option<DomainSet>,
    plain: Vec<Box<str>>,
    plain_index: Option<AhoCorasick>,
    regexes: SiteRegexes,
    polarity: MatchPolarity,
}

impl SiteMatcher {
    pub(super) fn heap_bytes(&self) -> usize {
        self.set.as_ref().map_or(0, DomainSet::heap_bytes)
            + self.plain_bytes
            + self
                .plain_index
                .as_ref()
                .map_or(0, AhoCorasick::memory_usage)
    }

    pub fn matches(&self, host: &str) -> bool {
        if host.is_empty() {
            return false;
        }
        match self.polarity {
            MatchPolarity::Positive => self.raw_match(host),
            MatchPolarity::Negated => !self.raw_match(host),
        }
    }

    fn raw_match(&self, host: &str) -> bool {
        if self.set.as_ref().is_some_and(|set| set.has(host)) {
            return true;
        }
        let plain = match &self.plain_index {
            Some(index) => index.is_match(host),
            None => self.plain.iter().any(|p| host.contains(&**p)),
        };
        plain || self.regexes.is_match(host)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub(crate) fn site(code: &str, domains: &[(i32, &str, &[&str])]) -> Vec<u8> {
        let entry = GeoSiteEntry {
            country_code: code.to_uppercase(),
            domain: domains
                .iter()
                .map(|(kind, value, attrs)| Domain {
                    kind: *kind,
                    value: (*value).to_string(),
                    attribute: attrs
                        .iter()
                        .map(|key| Attribute {
                            key: (*key).to_string(),
                        })
                        .collect(),
                })
                .collect(),
        };
        let body = entry.encode_to_vec();
        let mut out = vec![10];
        write_varint(&mut out, body.len() as u64);
        out.extend_from_slice(&body);
        out
    }

    /// A category of `GeoIP.dat` with the prefixes, as the file has them.
    pub(crate) fn ranges(code: &str, prefixes: &[(&[u8], u32)]) -> Vec<u8> {
        let cidrs = prefixes.iter().map(|(ip, prefix)| Cidr {
            ip: ip.to_vec(),
            prefix: *prefix,
        });
        let mut body = Vec::new();
        prost::encoding::string::encode(1, &code.to_uppercase(), &mut body);
        for cidr in cidrs {
            prost::encoding::message::encode(2, &cidr, &mut body);
        }
        let mut out = vec![10];
        write_varint(&mut out, body.len() as u64);
        out.extend_from_slice(&body);
        out
    }

    pub(crate) fn regexes_by_category(mut database: &[u8]) -> Vec<(String, Vec<String>)> {
        let mut categories = Vec::new();
        while let Some((&tag, mut rest)) = database.split_first() {
            assert_eq!(tag, 10);
            let length = read_varint(&mut rest).unwrap();
            let (body, next) = rest.split_at(usize::try_from(length).unwrap());
            database = next;
            let entry = GeoSiteEntry::decode(body).unwrap();
            let patterns: Vec<String> = entry
                .domain
                .into_iter()
                .filter(|domain| domain.kind == KIND_REGEX)
                .map(|domain| domain.value)
                .collect();
            if !patterns.is_empty() {
                categories.push((entry.country_code, patterns));
            }
        }
        categories
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Cursor;

    use super::testing::site;
    use super::*;

    #[test]
    fn a_category_cut_short_after_it_was_measured_is_an_error() {
        struct Shrunk(Cursor<Vec<u8>>, u64);
        impl Read for Shrunk {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl Seek for Shrunk {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                match to {
                    SeekFrom::End(0) => Ok(self.1),
                    to => self.0.seek(to),
                }
            }
        }
        let mut data = site("cn", &[(KIND_FULL, "a.cn", &[]), (KIND_FULL, "b.cn", &[])]);
        let measured = data.len() as u64;
        // The second domain's field: tag, length, type and value.
        data.truncate(data.len() - 10);
        let result = validate_site_reader(Shrunk(Cursor::new(data), measured), "cn", 4096);
        assert!(matches!(result, Err(DatError::ShortRead(_))), "{result:?}");
    }

    #[test]
    fn a_record_that_cannot_be_built_names_its_location_and_value() {
        for (kind, field, value, reason) in [
            (KIND_REGEX, "Regex", "hunter2(", "unclosed group"),
            (
                KIND_DOMAIN,
                "Domain",
                "hunter2.",
                "trailing dot is not allowed",
            ),
            (KIND_FULL, "Full", "hunter2.", "trailing dot is not allowed"),
        ] {
            let domain = Domain {
                kind,
                value: value.to_owned(),
                attribute: Vec::new(),
            };
            let err = SiteAccumulator::new(&[], MatchPolarity::Positive)
                .push("cn", 3, domain)
                .unwrap_err();
            let text = err.to_string();
            assert!(
                text.starts_with(&format!("cn record 3: invalid {field}: {value:?}: ")),
                "{text}"
            );
            assert!(text.contains(reason), "{text}");
        }
    }

    #[test]
    fn load_site_streams_past_other_categories_and_enforces_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("GeoSite.dat");
        let mut data = site("cn", &[(KIND_DOMAIN, "baidu.com", &[])]);
        data.extend(site("google", &[(KIND_FULL, "www.google.com", &[])]));
        data.extend(site("ads", &[(KIND_PLAIN, "adservice", &["ads"])]));
        std::fs::write(&path, &data).unwrap();
        let matcher = load_site_file(
            File::open(&path).unwrap(),
            "GOOGLE",
            &[],
            MatchPolarity::Positive,
            4096,
        )
        .unwrap();
        assert!(matcher.matches("www.google.com") && !matcher.matches("a.www.google.com"));
        assert!(matches!(
            load_site_file(
                File::open(&path).unwrap(),
                "nope",
                &[],
                MatchPolarity::Positive,
                4096,
            ),
            Err(DatError::CodeNotFound)
        ));
        let load_err = load_site_file(
            File::open(&path).unwrap(),
            "cn",
            &[],
            MatchPolarity::Positive,
            8,
        )
        .unwrap_err();
        assert!(
            matches!(load_err, DatError::Budget(BudgetExceeded { limit: 8, .. })),
            "{load_err}"
        );
        let err = validate_site_reader(File::open(&path).unwrap(), "cn", 8).unwrap_err();
        assert!(
            matches!(err, DatError::Budget(BudgetExceeded { limit: 8, .. })),
            "{err}"
        );
        validate_site_reader(File::open(&path).unwrap(), "cn", 4096).unwrap();
    }

    #[test]
    fn site_matcher_group_semantics_via_streaming_loader() {
        let bytes = site(
            "x",
            &[
                (KIND_DOMAIN, "baidu.com", &[]),
                (KIND_FULL, "exact.example", &[]),
                (KIND_PLAIN, "adservice", &[]),
                (KIND_REGEX, r"^ad[0-9]+\.net$", &[]),
            ],
        );
        let matcher =
            load_site_file(Cursor::new(&bytes), "x", &[], MatchPolarity::Positive, 4096).unwrap();
        assert!(matcher.matches("baidu.com") && matcher.matches("www.baidu.com"));
        assert!(matcher.matches("exact.example") && !matcher.matches("a.exact.example"));
        assert!(matcher.matches("my-adservice-1.org"));
        assert!(matcher.matches("ad42.net") && !matcher.matches("bad42.net"));
        assert!(!matcher.matches("") && !matcher.matches("google.com"));
        let negated =
            load_site_file(Cursor::new(&bytes), "x", &[], MatchPolarity::Negated, 4096).unwrap();
        assert!(negated.matches("google.com") && !negated.matches("baidu.com"));
        assert!(!negated.matches(""));
    }

    #[test]
    fn attributes_filter_the_category_via_streaming_loader() {
        let bytes = site(
            "x",
            &[
                (KIND_DOMAIN, "a.com", &["ads"]),
                (KIND_DOMAIN, "b.com", &["cn"]),
                (KIND_DOMAIN, "c.com", &["ads", "cn"]),
            ],
        );
        let matcher = load_site_file(
            Cursor::new(&bytes),
            "x",
            &["ads".to_string(), "cn".to_string()],
            MatchPolarity::Positive,
            4096,
        )
        .unwrap();
        assert!(matcher.matches("c.com") && !matcher.matches("a.com") && !matcher.matches("b.com"));
    }

    #[test]
    fn a_name_no_category_has_is_damage_and_not_an_allocation() {
        let longest = "a".repeat(LONGEST_CODE as usize);
        let file = |code: &str| Cursor::new(super::testing::ranges(code, &[(&[1, 2, 3, 0], 24)]));
        assert!(load_ranges(file(&longest), &longest, u64::MAX).is_ok());
        let longer = format!("{longest}a");
        let refused = load_ranges(file(&longer), &longer, u64::MAX).map(drop);
        assert!(refused.is_err_and(|err| err.is_damage()));
    }

    #[test]
    fn find_entry_rejects_lengths_past_stream_end() {
        let mut oversized_entry = vec![10];
        write_varint(&mut oversized_entry, 1 << 40);
        oversized_entry.extend_from_slice(&[10, 2, b'c', b'n']);
        assert!(matches!(
            validate_site_reader(Cursor::new(oversized_entry), "cn", 4096),
            Err(DatError::Invalid)
        ));

        let mut oversized_code = vec![10, 4, 10];
        write_varint(&mut oversized_code, 999);
        oversized_code.extend_from_slice(b"cn");
        assert!(matches!(
            validate_site_reader(Cursor::new(oversized_code), "cn", 4096),
            Err(DatError::Invalid)
        ));
    }
}
