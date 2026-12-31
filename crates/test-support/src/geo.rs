use std::net::IpAddr;

fn field(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let mut length = body.len();
    while length >= 0x80 {
        out.push(length as u8 | 0x80);
        length >>= 7;
    }
    out.push(length as u8);
    out.extend_from_slice(body);
    out
}

/// A `GeoIP.dat` of the categories, each a code and its prefixes.
pub fn geoip_dat(categories: &[(&str, &[&str])]) -> Vec<u8> {
    let prefix = |text: &&str| {
        let (addr, bits) = text.split_once('/').unwrap();
        let addr = match addr.parse().unwrap() {
            IpAddr::V4(addr) => addr.octets().to_vec(),
            IpAddr::V6(addr) => addr.octets().to_vec(),
        };
        let bits: u8 = bits.parse().unwrap();
        field(0x12, &[field(0x0a, &addr), vec![0x10, bits]].concat())
    };
    let category = |(code, prefixes): &(&str, &[&str])| {
        let prefixes: Vec<u8> = prefixes.iter().flat_map(prefix).collect();
        let code = field(0x0a, code.to_uppercase().as_bytes());
        field(0x0a, &[code, prefixes].concat())
    };
    categories.iter().flat_map(category).collect()
}
